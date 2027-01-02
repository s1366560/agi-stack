import React, { useState } from 'react';
import { Power, RefreshCw, ShieldCheck, Sliders, Trash2 } from 'lucide-react';
import { ConfirmDialog } from '@agistack/ui-primitives';

import type { RenderTask } from './PluginListNavigation';
import { installedCount, PluginInstalledRows, type InstalledBundle } from './PluginInstalledBundles';
import { PluginRollback, type RollbackAction } from './PluginRollback';
import { PluginRetirements } from './PluginRetirements';
import { PluginGrantsEditor } from './PluginGrantsEditor';
import { pluginKindLabel, type PluginTranslate } from './pluginLabels';
import { useI18n } from '@/i18n/localeRuntime';
import { categoryOf, type Access } from '@/host/settings/catalog';
import type { UiAssemblySettingsSectionDto as Section } from '@/generated/UiAssemblySettingsSectionDto';
import type { PluginRuntimeKind } from '@/generated/PluginRuntimeKind';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import type { PluginUpdateCandidateDto } from '@/generated/PluginUpdateCandidateDto';

export interface PluginEditorOptions {
  access: Access;
  sections?: Section[];
  onConfigure?: (plugin: InstalledPluginDto) => void;
}

export interface PluginInstalledTabProps extends PluginEditorOptions {
  location?: React.RefObject<InstalledLocation>;
  progress?: RenderTask;
  renderSidecar?: (id:string) => React.ReactNode;
  plugins: InstalledPluginDto[];
  bundles?: InstalledBundle[];
  updates?: PluginUpdateCandidateDto[];
  checkingUpdates?: boolean;
  batchState?: 'previewing' | 'review' | 'applying';
  patchRevision?: number;
  refreshing?: boolean;
  onToggle: (pluginId: string, enabled: boolean, cascade?: boolean) => Promise<void>;
  onUpdatePermissions: (pluginId: string, grantedPermissions: string[], revision: number) => Promise<void>;
  onUpdate: (pluginId: string, targetVersion?: string) => Promise<void>;
  onRollback?: RollbackAction;
  onCheckUpdates?: () => Promise<void>;
  onUpdateAll?: (updates: PluginUpdateCandidateDto[]) => Promise<void>;
  onRetirementChanged?: () => Promise<void>;
  onUninstall: (pluginId: string) => Promise<void>;
}

type KindFilter = 'all' | PluginRuntimeKind;
export type InstalledLocation = { filter: KindFilter; expanded: string | null };

function stateLabel(t: PluginTranslate, state: string): string {
  switch (state) {
    case 'pending': return t('plugin.installedTab.pending');
    case 'loading': return t('plugin.installedTab.loading');
    case 'active': return t('plugin.installedTab.active');
    case 'failed': return t('plugin.installedTab.failed');
    case 'unloading': return t('plugin.installedTab.unloading');
    case 'disposed': return t('plugin.installedTab.disposed');
    default: return state;
  }
}

const automationBundle = 'agistack.automations';
const component = (plugin:InstalledPluginDto) => plugin.source === 'component:' + automationBundle;

function sourceLabel(t: PluginTranslate, source: string): string {
  if (source === 'packaged') return t('plugin.installedTab.packaged');
  if (source === 'local') return t('plugin.installedTab.local');
  if (source.startsWith('local:')) return t('plugin.installedTab.localPath', { path: source.slice(6) });
  if (source.startsWith('market:')) return t('plugin.installedTab.market', { index: source.slice(7) });
  if (source.startsWith('url:')) return t('plugin.installedTab.url', { url: source.slice(4) });
  return source;
}

export function PluginInstalledTab({
  location, progress, renderSidecar, plugins, bundles = [], updates: candidates = [], checkingUpdates = false, batchState, patchRevision, refreshing,
  access, sections = [], onConfigure,
  onToggle,
  onUpdatePermissions,
  onUpdate,
  onRollback,
  onCheckUpdates,
  onUpdateAll,
  onRetirementChanged,
  onUninstall,
}: PluginInstalledTabProps): React.JSX.Element {
  const [filter, setFilter] = useState<KindFilter>(() => location?.current.filter ?? 'all');
  const { t } = useI18n();
  const [expanded, setExpanded] = useState<string | null>(() => location?.current.expanded ?? null);
  React.useLayoutEffect(() => {
    if (location) location.current = { filter, expanded };
  }, [location,filter,expanded]);

  const [showSystem, setShowSystem] = useState(false);
  const [editingPermsId, setEditingPermsId] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [pendingAction, setPendingAction] = useState<{
    pluginId: string;
    kind: 'disable' | 'cascade' | 'uninstall';
    version: string;
    revision?: number;
  } | null>(null);

  const listId = React.useId();
  const allVersions = new Map(plugins.map(p => [p.id, p.version]));
  const allUpdatesById = new Map(
    candidates
      .filter(u => allVersions.get(u.plugin_id) === u.current_version)
      .map(u => [u.plugin_id, u]),
  );
  const isHiddenSystem = (p: InstalledPluginDto) =>
    p.listed_by_default === false && !allUpdatesById.has(p.id) && p.state !== 'failed';
  const hiddenSystemCount = plugins.filter(isHiddenSystem).length;
  const hasSystemComponents = plugins.some(p => p.listed_by_default === false);
  const listedPlugins = showSystem ? plugins : plugins.filter(p => !isHiddenSystem(p));
  const visible = listedPlugins.filter(p => filter === 'all' || p.kind === filter);
  const names = new Map<string, number>();
  for (const plugin of plugins) {
    const name = plugin.name.trim();
    names.set(name, (names.get(name) ?? 0) + 1);
  }
  const targetName = (plugin: InstalledPluginDto) => {
    const name = plugin.name.trim();
    return !name ? plugin.id : names.get(name) === 1 ? name : name + ' · ' + plugin.id;
  };
  const versions = new Map(visible.map(p => [p.id, p.version]));
  // The host can verify a signed predecessor even when it cannot be loaded.
  // Show those candidates explicitly and revalidate them in the batch preview.
  const managed = new Set(plugins.filter(component).map(p=>p.id));
  const updates = candidates.filter(u => !managed.has(u.plugin_id) &&
    (versions.get(u.plugin_id) === u.current_version || (filter === 'all' && !allVersions.has(u.plugin_id))));
  const actionableUpdates = updates.filter(u => !u.requires_client_upgrade);
  const unloaded = actionableUpdates.filter(u => !allVersions.has(u.plugin_id));
  const updatesById = new Map(updates.map((u) => [u.plugin_id, u]));
  const updatesBusy = !!batchState || checkingUpdates || refreshing || busyId !== null;
  const desktopUpdater = typeof window !== 'undefined' ? window.agistackDesktop?.updater : undefined;

  const reviewUpdate = (id: string) => {
    const pending = updatesById.get(id);
    if (pending?.requires_client_upgrade) return;
    setBusyId(id);
    void onUpdate(id, pending?.latest_version).finally(() => setBusyId(null));
  };

  const filters: { id: KindFilter; label: string }[] = [
    { id: 'all', label: t('plugin.installedTab.all') },
    { id: 'native_module', label: t('plugin.installedTab.native') },
    { id: 'wasm_js', label: 'WASM / JS' },
    { id: 'wasm_module', label: t('plugin.compiledWasm') },
    { id: 'mcp', label: 'MCP' },
    { id: 'declarative', label: t('plugin.marketDeclarative') },
  ];
  const filterButtons = filters.map(({ id, label }) => ({
    id,
    label,
    count: id === 'all' ? installedCount(listedPlugins, bundles) : listedPlugins.filter((p) => p.kind === id).length,
  }));

  const pending = pendingAction && access.can_manage_plugins && pendingAction.revision === patchRevision
    ? visible.find(p => p.id === pendingAction.pluginId && p.version === pendingAction.version &&
      (pendingAction.kind === 'uninstall' ? p.can_uninstall && !component(p) : p.id!==automationBundle && p.enabled))
    : undefined;
  React.useLayoutEffect(() => {
    if (pendingAction && !pending) setPendingAction(null);
  }, [pendingAction, pending]);

  const ask = (button: HTMLButtonElement, plugin: InstalledPluginDto, kind: NonNullable<typeof pendingAction>['kind']) => {
    button.focus();
    setPendingAction({pluginId: plugin.id, kind, version: plugin.version, revision: patchRevision});
  };
  const action = pendingAction?.kind ?? 'disable';
  const target = pending ? targetName(pending) : '';
  const count = pending?.dependents.length ?? 0;
  const affectsTerminals = pending && plugins.some(plugin =>
    plugin.enabled && plugin.provides.includes('capability:terminals') &&
    (plugin.id === pending.id || (action === 'cascade' && pending.dependents.includes(plugin.id)))
  );
  const detach = pending?.id === automationBundle && action === 'uninstall';
  const confirmLabel = detach ? t('plugin.bundle.detach') : action === 'cascade' ? t('plugin.installedTab.cascadeDisable', {count})
    : t(action === 'disable' ? 'plugin.disable' : 'plugin.installedTab.uninstall');
  const runConfirmed = () => {
    if (!pending || busyId !== null) return;
    setPendingAction(null);
    setBusyId(pending.id);
    const run = action === 'uninstall' ? onUninstall(pending.id) : onToggle(pending.id, false, action === 'cascade');
    void run.finally(() => setBusyId(null));
  };

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      <div style={{ display: 'flex', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}>
        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap', alignItems: 'center' }}>
          {filterButtons.filter(b => b.id === 'all' || b.count > 0).map((btn) => (
            <button
              key={btn.id}
              type="button"
              className={`btn sm ${filter === btn.id ? 'primary' : 'ghost'}`}
              disabled={!!batchState}
              onClick={() => setFilter(btn.id)}
            >
              {t('plugin.installedTab.filter', { kind: btn.label, count: btn.count })}
            </button>
          ))}
          {(hiddenSystemCount > 0 || (showSystem && hasSystemComponents)) && (
            <button
              type="button"
              className="btn ghost sm"
              data-testid="installed-show-system"
              disabled={!!batchState}
              onClick={() => setShowSystem((v) => !v)}
            >
              {showSystem
                ? t('plugin.installedHideSystem')
                : t('plugin.installedShowSystem', { count: hiddenSystemCount })}
            </button>
          )}
        </div>
        {access.can_manage_plugins && (onCheckUpdates || (onUpdateAll && actionableUpdates.length > 0)) && (
          <div style={{ display: 'flex', gap: 6, alignItems: 'center' }}>
            {onCheckUpdates && (
              <button
                type="button"
                className="btn sm"
                disabled={updatesBusy}
                onClick={() => void onCheckUpdates()}
              >
                <RefreshCw size={12} />
                {checkingUpdates ? t('plugin.installedTab.checking') : t('plugin.installedTab.checkUpdates')}
              </button>
            )}
            {onUpdateAll && actionableUpdates.length > 0 && (
              <button
                type="button"
                className="btn primary sm"
                data-testid="plugin-update-all"
                disabled={updatesBusy}
                onClick={() => void onUpdateAll(actionableUpdates)}
              >
                {t('plugin.installedTab.updateAll', { count: actionableUpdates.length })}
              </button>
            )}
          </div>
        )}
      </div>

      <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }} inert={!!batchState}>
        {access.can_manage_plugins && onUpdateAll && unloaded.map(update => (
          <div className="card installed-plugin" key={update.plugin_id}
            data-testid={'unloaded-update-' + update.plugin_id}>
            <div className="plugin-summary">
              <div className="plugin-name">
                <strong>{update.name}</strong><span>{update.plugin_id}</span>
              </div>
              <button type="button" className="btn primary sm" disabled={updatesBusy}
                aria-label={t('plugin.installedTab.updateVersion', {
                  current: update.current_version, latest: update.latest_version,
                }) + ' · ' + update.name + ' · ' + update.plugin_id}
                onClick={() => void onUpdateAll([update])}>
                <RefreshCw size={12} />
                {t('plugin.installedTab.updateVersion', {
                  current: update.current_version, latest: update.latest_version,
                })}
              </button>
              {progress?.(update.plugin_id)}
              <span className="pill warn">{t('plugin.installedTab.unloaded')}</span>
            </div>
          </div>
        ))}
        <PluginInstalledRows plugins={visible} bundles={filter === 'all' ? bundles : []} expanded={expanded}>
        {(plugin, hidden) => {
          const open = plugin.id === expanded;
          const sidecar = renderSidecar?.(plugin.id);
          const labelId = listId + '-' + encodeURIComponent(plugin.id);
          // Reference the visible action itself so its translation and version stay in sync.
          const labelled = (action: string) => {
            const id = labelId + ':' + action;
            return { id, 'aria-labelledby': id + ' ' + labelId };
          };
          const permissions = new Set([
            ...plugin.permissions_required, ...(plugin.permissions_optional ?? []), ...plugin.permissions_granted,
          ]);
          const bundle = plugin.id === automationBundle;
          const release = plugin.release;
          const section = sections.find(s => s.plugin_id === plugin.id);
          const preconfigure = !plugin.enabled && access.can_manage_plugins && plugin.config_schema &&
            plugin.config_revision !== 0;
          const canConfigure = !bundle && !!onConfigure && (section || preconfigure);
          const pendingUpdate = updatesById.get(plugin.id);
          return (
            <div key={plugin.id} data-plugin-item={plugin.id} hidden={hidden}
              style={hidden ? { display: 'none' } : undefined} className="card installed-plugin" data-testid={`installed-plugin-${plugin.id}`}>
              <div className="plugin-summary">
                <button type="button" className="plugin-name" data-list-control aria-expanded={open}
                  data-testid={'details-' + plugin.id} onClick={() => {
                    setExpanded(open ? null : plugin.id);
                    setEditingPermsId(null);
                  }}>
                  <strong id={labelId}>{targetName(plugin)}</strong>
                  <span>{bundle ? t('plugin.bundle.help') : plugin.description}</span>
                  {component(plugin) && <span>{t('plugin.bundle.component')}</span>}
                </button>
                {progress?.(plugin.id)}
                {pendingUpdate && access.can_manage_plugins && (pendingUpdate.requires_client_upgrade ? (
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                    <button
                      type="button"
                      className="btn sm"
                      {...labelled('upgrade')}
                      data-testid={`update-upgrade-required-${plugin.id}`}
                      disabled
                    >
                      {pendingUpdate.min_client_version ?? pendingUpdate.min_host_version
                        ? t('plugin.installedTab.updateRequiresUpgrade', {
                            version: pendingUpdate.upgrade_version ?? pendingUpdate.latest_version,
                            minVersion: pendingUpdate.min_client_version ?? pendingUpdate.min_host_version ?? '',
                          })
                        : t('plugin.installedTab.updateRequiresUpgradeGeneric', {
                            version: pendingUpdate.upgrade_version ?? pendingUpdate.latest_version,
                          })}
                    </button>
                    {desktopUpdater ? (
                      <button
                        type="button"
                        className="btn ghost sm"
                        {...labelled('client')}
                        data-testid={`installed-client-upgrade-${plugin.id}`}
                        onClick={() => void desktopUpdater.checkForUpdates()}
                      >
                        {t('plugin.marketUpgradeClientCta')}
                      </button>
                    ) : (
                      <span
                        style={{ fontSize: 11, color: 'var(--text-muted)' }}
                        data-testid={`installed-upgrade-guidance-${plugin.id}`}
                      >
                        {pendingUpdate.min_client_version ?? pendingUpdate.min_host_version
                          ? t('plugin.webUpgradeGuidance', {
                              minVersion: pendingUpdate.min_client_version ?? pendingUpdate.min_host_version ?? '',
                            })
                          : t('plugin.webUpgradeGuidanceGeneric')}
                      </span>
                    )}
                  </div>
                ) : (
                  <button
                    type="button"
                    className="btn primary sm"
                    {...labelled('update')}
                    data-testid={`update-available-${plugin.id}`}
                    disabled={updatesBusy}
                    onClick={() => reviewUpdate(plugin.id)}
                  >
                    <RefreshCw size={12} />
                    {t('plugin.installedTab.updateVersion', {
                      current: pendingUpdate.current_version, latest: pendingUpdate.latest_version,
                    })}
                  </button>
                ))}
                {bundle ? <span className="pill">{t('plugin.installed')}</span> :
                  sidecar ? <span className="pill">{t('common.enabled')}</span> :
                  <span className={'pill ' + (!plugin.enabled ? '' : plugin.state === 'active' ? 'ok' : 'err')}>
                    {plugin.enabled ? stateLabel(t, plugin.state) : t('common.disabled')}
                  </span>}
                {!bundle && access.can_manage_plugins && <button
                  type="button"
                  className="btn sm"
                  {...labelled('toggle')}
                  data-testid={`toggle-plugin-${plugin.id}`}
                  disabled={refreshing || busyId != null || patchRevision == null}
                  onClick={event => {
                    if (!plugin.enabled) {
                      setBusyId(plugin.id);
                      void onToggle(plugin.id, true, false).finally(() => setBusyId(null));
                      return;
                    }
                    ask(event.currentTarget, plugin, 'disable');
                  }}
                >
                  <Power size={12} />
                  {plugin.enabled ? t('plugin.disable') : t('plugin.enable')}
                </button>}
                {!component(plugin) && release && access.can_manage_plugins && access.can_inspect_plugins && onRollback && release.previous_artifact && (
                  <PluginRollback
                    pluginId={plugin.id} labelId={labelId} version={plugin.version} release={release}
                    canManageGrants={!!access.can_manage_grants} disabled={!!updatesBusy}
                    patchRevision={patchRevision}
                    onRollback={(id, ...args) => {
                      setBusyId(id);
                      return onRollback(id, ...args).finally(() => setBusyId(null));
                    }}
                  />
                )}
              </div>
              {sidecar}
              {open && <div className="plugin-details">
                <div className="plugin-summary">
                  <strong>{t('settings.overview')}</strong>
                  <span className="mono">v{plugin.version}</span>
                  {canConfigure && <button type="button" className="btn sm"
                    {...labelled('configure')}
                    data-testid={'edit-config-' + plugin.id} onClick={() => onConfigure(plugin)}>
                    <Sliders size={12} />
                    {section && categoryOf(section) !== 'plugin' ? t('settings.title') : t('settings.configure')}
                  </button>}
                </div>
                {release && <div className="plugin-summary">
                  <strong>{t('plugin.activeRelease')}</strong>
                  <span style={{ fontSize: 12, color: 'var(--text-muted)' }}>
                    {t('plugin.artifactDigest')}{' '}
                    <code title={release.artifact}>
                      {release.artifact.length > 12 ? `${release.artifact.slice(0, 12)}…` : release.artifact}
                    </code>
                  </span>
                  {release.unavailable_optional.length > 0 && <small>
                    {t('plugin.optionalMissing', { names: release.unavailable_optional.join(', ') })}
                  </small>}
                </div>}
                {!!preconfigure && <small>{t('settings.inactive')}</small>}
                {!plugin.enabled && plugin.has_settings_view && !preconfigure && <small>{t('plugin.needsActive')}</small>}
                {plugin.last_error && <div role="alert" className="host-issue">{t('notice.pluginIssue')}</div>}
                {!bundle && <div className="plugin-summary">
                  <strong>{t('settings.privileges')}</strong>
                  <span>{plugin.permissions_granted.length}/{permissions.size}</span>
                  {plugin.dependencies.map(dep => <span key={dep} className="pill mono">← {dep}</span>)}
                  {plugin.dependents.map(dep => <span key={dep} className="pill mono">→ {dep}</span>)}
                {access.can_manage_plugins && plugin.enabled && plugin.dependents.length > 0 && (
                  <button
                    type="button"
                    className="btn ghost sm"
                    {...labelled('cascade')}
                    data-testid={`cascade-disable-${plugin.id}`}
                    disabled={refreshing || busyId != null || patchRevision == null}
                    title={t('plugin.installedTab.cascadeHint', { count: plugin.dependents.length })}
                    onClick={event => {
                      ask(event.currentTarget, plugin, 'cascade');
                    }}
                  >
                    <Power size={12} />
                    {t('plugin.installedTab.cascadeDisable', { count: plugin.dependents.length })}
                  </button>
                )}

                {access.can_manage_grants && <button
                  type="button"
                  className="btn ghost sm"
                  disabled={refreshing || patchRevision == null}
                  {...labelled('grants')}
                  data-testid={`edit-perms-${plugin.id}`}
                  onClick={() =>
                    editingPermsId === plugin.id
                      ? setEditingPermsId(null)
                      : setEditingPermsId(plugin.id)
                  }
                >
                  <ShieldCheck size={12} />
                  {t('settings.permissions')}
                </button>}
                </div>}
                {!bundle && <small className="mono">{plugin.permissions_granted.join(' · ')}</small>}

                {!bundle && access.can_manage_grants && editingPermsId === plugin.id && patchRevision != null &&
                  <PluginGrantsEditor plugin={plugin} revision={patchRevision}
                    onSave={onUpdatePermissions} close={() => setEditingPermsId(current => current === plugin.id ? null : current)} />}
                <details>
                  <summary>{t('settings.advanced')}</summary>
                  <div className="plugin-technical mono">
                    <div>{plugin.id} · {sourceLabel(t, plugin.source)} · {pluginKindLabel(t, plugin.kind)}</div>
                    {[...plugin.provides, ...plugin.tools, ...plugin.ui_slots.map(slot => slot.slot)]
                      .map((v, i) => <span key={i} className="pill">{v}</span>)}
                    {plugin.routes.map(r => <div key={r.method + r.path}>{r.method} {r.path}</div>)}
                    {plugin.ui_commands.map(cmd => cmd.event_topic && <div key={cmd.id}>{cmd.event_topic}</div>)}
                  </div>
                  <div className="plugin-summary">
                {!component(plugin) && access.can_manage_plugins && plugin.source !== 'packaged' && (
                  <button
                    type="button"
                    className="btn ghost sm"
                    {...labelled('advanced')}
                    data-testid={`advanced-update-${plugin.id}`}
                    disabled={updatesBusy || Boolean(pendingUpdate?.requires_client_upgrade)}
                    onClick={() => reviewUpdate(plugin.id)}
                  >
                    <RefreshCw size={12} />
                    {pendingUpdate?.requires_client_upgrade
                      ? (pendingUpdate.min_client_version ?? pendingUpdate.min_host_version
                          ? t('plugin.installedTab.updateRequiresUpgrade', {
                              version: pendingUpdate.upgrade_version ?? pendingUpdate.latest_version,
                              minVersion: pendingUpdate.min_client_version ?? pendingUpdate.min_host_version ?? '',
                            })
                          : t('plugin.installedTab.updateRequiresUpgradeGeneric', {
                              version: pendingUpdate.upgrade_version ?? pendingUpdate.latest_version,
                            }))
                      : t('plugin.installedTab.update')}
                  </button>
                )}

                {!component(plugin) && access.can_manage_plugins && plugin.can_uninstall && (
                  <button
                    type="button"
                    className="btn ghost sm"
                    disabled={busyId != null}
                    {...labelled('uninstall')}
                    onClick={event => {
                      ask(event.currentTarget, plugin, 'uninstall');
                    }}
                  >
                    <Trash2 size={12} />
                    {t(bundle ? 'plugin.bundle.detach' : 'plugin.installedTab.uninstall')}
                  </button>
                )}
              </div>

                </details>
              </div>}
            </div>
          );
        }}
        </PluginInstalledRows>
      </div>
      {access.can_manage_plugins && access.can_manage_grants && !batchState && (
        <PluginRetirements key={patchRevision} onChanged={onRetirementChanged} />
      )}
      <ConfirmDialog
        open={!!pending}
        tone="danger"
        title={detach ? t('plugin.bundle.detach') : t(`plugin.confirm.${action}Title`, { name: target })}
        description={detach ? t('plugin.bundle.keep') : pending && [
          t(`plugin.confirm.${action}Desc`, {id: pending.id, count, deps: pending.dependents.join(', ')}),
          affectsTerminals && t('plugin.confirm.terminalImpact'),
        ].filter(Boolean).join(' ')}
        confirmLabel={confirmLabel}
        confirmAriaLabel={confirmLabel + ' · ' + target}
        cancelLabel={t('common.cancel')}
        busy={busyId !== null}
        onCancel={() => setPendingAction(null)}
        onConfirm={runConfirmed}
      />
    </div>
  );
}
