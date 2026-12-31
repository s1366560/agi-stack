import { registerRestartGuard } from './desktopRestart';
import { useDeveloperMode } from './developerMode';
import { focusSurface } from '@/host/frame/focus';
import React, { Suspense, useCallback, useLayoutEffect, useRef, useState } from 'react';
import { ArrowUpRight, Bell, Boxes, Cpu, FolderCog, Globe, Radio, Shield, Sliders, Workflow, X } from 'lucide-react';
import { ConfirmDialog } from '@agistack/ui-primitives';
import { GeneralSettingsPane } from '@/host/settings/GeneralSettingsPane';
import type { NotificationPreferences } from '@/host/notifications/preferences';
import { NotificationSettingsPane } from '@/host/settings/NotificationSettingsPane';
import { canOpen, categoryOf, common, desktopSettings, searchResults, targetOf, type Access } from '@/host/settings/catalog';
import { hostMatches, scopeLabel } from './settings/destinations';
import { orderedSections, settingsLocation, type useSettingsNavigation } from './settings/navigation';
import { localizeSectionName } from '@/host/layout/viewLabels';
import { UnifiedSettingsAssembler, type UnifiedSettingsAssemblerProps } from '@/host/UnifiedSettingsAssembler';
import { useI18n } from '@/i18n/localeRuntime';
import { SlotEntryBoundary, SlotHost } from '@/slots/SlotRegistry';
import type { UiAssemblySettingsSectionDto as Section } from '@/generated/UiAssemblySettingsSectionDto';

const NetworkSecurityPane = React.lazy(() =>
  import('@/host/settings/NetworkSecurityPane').then(mod => ({ default: mod.NetworkSecurityPane })));
const Security = React.lazy(() =>
  import('@/host/HostSecurityAdminPanel').then(mod => ({ default: mod.HostSecurityAdminPanel })));
const Inspector = React.lazy(() =>
  import('@/host/HostEventRouteInspector').then(mod => ({ default: mod.HostEventRouteInspector })));

export type SettingsCloseGuard = () => boolean | string;

interface Props extends Omit<UnifiedSettingsAssemblerProps, 'section' | 'inactive' | 'canManageConfig'> {
  open: boolean;
  identity?: React.ReactNode;
  notificationPreferences?: NotificationPreferences;
  feedback?: string;
  initialCategory?: string;
  navigation?: ReturnType<typeof useSettingsNavigation>;
  pendingView?: boolean;
  sections: Section[];
  generations?: Record<string, string>;
  inactiveSection?: Section;
  access?: Access;
  profile?: string;
  onClose: () => void;
}

export function SettingsModal(props: Props) {
  if (!props.open) return null;
  const p = props.principal;
  return <SettingsDialog key={JSON.stringify([p?.tenant_id, p?.project_id, p?.user_id, p?.role, p?.auth_method, p?.permissions])} {...props} />;
}

function SettingsDialog({ initialCategory = 'general', initialTarget, inactiveSection: inactive, sections, generations, principal, identity, feedback, notificationPreferences,
  navigation, pendingView, access = {}, profile = 'local', onClose, onNavigateView, onNotify, onRefreshAssembly, makeSdk }: Props) {
  const { t, locale } = useI18n();
  const developerMode = useDeveloperMode();
  const ref = useRef<HTMLDialogElement>(null);
  const search = useRef<HTMLInputElement>(null);
  const guards = useRef(new Set<SettingsCloseGuard>());
  const [leavePrompt, setLeavePrompt] = useState<{ message: string; proceed: () => void } | null>(null);
  const leavePromptRef = useRef(leavePrompt);
  leavePromptRef.current = leavePrompt;
  const [query, setQuery] = useState('');
  const queryRef = useRef(query);
  queryRef.current = query;

  const registerCloseGuard = useCallback((guard: SettingsCloseGuard) => {
    guards.current.add(guard);
    return () => { guards.current.delete(guard); };
  }, []);

  useLayoutEffect(()=>registerRestartGuard('settings',()=>{
    const values=[...guards.current].map(guard=>guard());
    return values.includes(false)?'busy':values.every(value=>value===true)?'ready':'dirty';
  }),[]);

  const runGuarded = useCallback((proceed: () => void) => {
    if (leavePromptRef.current) return false;
    let promptMessage: string | null = null;
    for (const guard of guards.current) {
      const result = guard();
      if (result === false) return false;
      if (typeof result === 'string' && promptMessage === null) {
        promptMessage = result;
      }
    }
    if (promptMessage !== null) {
      leavePromptRef.current = {message: promptMessage, proceed};
      setLeavePrompt(leavePromptRef.current);
      return false;
    }
    proceed();
    return true;
  }, []);

  const externalGuard = navigation?.guard;
  useLayoutEffect(() => {
    if (!externalGuard) return;
    externalGuard.current = runGuarded;
    return () => { externalGuard.current = null; };
  }, [externalGuard, runGuarded]);

  const close = useCallback(() => {
    runGuarded(onClose);
  }, [runGuarded, onClose]);

  const navigate = useCallback((view: string) => {
    runGuarded(() => {
      onClose();
      onNavigateView(view);
    });
  }, [runGuarded, onClose, onNavigateView]);

  useLayoutEffect(() => {
    const dialog = ref.current!;
    const previous = document.activeElement;
    if (dialog.showModal) dialog.showModal();
    else dialog.open = true;
    return () => {
      dialog.close?.();
      if (previous instanceof HTMLElement) queueMicrotask(() => focusSurface(previous));
    };
  }, []);

  useLayoutEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.isComposing || leavePromptRef.current) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopImmediatePropagation();
        if (queryRef.current) {
          setQuery('');
          search.current?.focus();
          return;
        }
        close();
      } else if ((e.metaKey || e.ctrlKey) && e.key === ',') {
        e.preventDefault();
        e.stopImmediatePropagation();
        close();
      }
    };
    window.addEventListener('keydown', onKey);
    const unbind = window.agistackDesktop?.onMenuCommand?.(command => {
      if (command === 'open-settings') close();
    });
    return () => {
      window.removeEventListener('keydown', onKey);
      unbind?.();
    };
  }, [close]);

  const term = query.trim().toLowerCase();
  const display = (section: Section) => profile === 'desktop' ? desktopSettings(section, locale, t) : section;
  const catalog = orderedSections(sections.map(display));
  const inactiveSection = inactive && display(inactive);
  if (inactiveSection && access.can_manage_plugins && !sections.some(s => s.plugin_id === inactiveSection.plugin_id)) {
    catalog.push(inactiveSection);
  }
  const [local, chooseLocal] = useState(() => settingsLocation(catalog, initialCategory, initialTarget));
  const selection = navigation?.location ?? local;
  const select = navigation?.select ?? chooseLocal;
  const entries = [
    { id: 'general', label: t('settings.cat.general'), icon: Sliders, keywords: 'general 通用 语言 language theme 外观 主题 font 字号 message 消息 shortcuts 快捷键 developer 开发者' },
    ...(notificationPreferences ? [{ id: 'notifications', label: t('notice.title'), icon: Bell, keywords: 'notifications mute 通知 插件 静音' }] : []),
    { id: 'models', label: t('settings.cat.models'), icon: Cpu, keywords: 'models 模型 api key provider 提供商 目录' },
    { id: 'agent-loop', label: t('settings.cat.agentLoop'), icon: Workflow, keywords: 'agent 智能体 permissions 权限 预设 preset' },
    { id: 'workspace', label: t('settings.cat.workspace'), icon: FolderCog, keywords: 'workspace 工作区 目录 folder sandbox 沙箱 lsp 语言服务器' },
    { id: 'network', label: t('settings.cat.network'), icon: Globe, keywords: 'network 网络 安全 ssrf proxy 代理 白名单 黑名单 allowlist blocklist policy 策略' },
    ...catalog.filter(s => categoryOf(s).startsWith('section:')).map(s => ({
      id: categoryOf(s),
      label: localizeSectionName(t, s.plugin_id, s.plugin_name),
      icon: Sliders,
      keywords: s.plugin_name,
    })),
    ...(profile !== 'desktop' || selection.category === 'security'
      ? [{ id: 'security', label: t('settings.cat.security'), icon: Shield, keywords: 'users security 用户 角色 租户 权限' }]
      : []),
    ...(developerMode || selection.category === 'inspector'
      ? [{ id: 'inspector', label: t('settings.cat.inspector'), icon: Radio, keywords: 'events routes 事件 路由' }]
      : []),
    { id: 'plugins', label: t('settings.cat.plugins'), icon: Boxes, keywords: 'plugins 插件 市场' },
  ].filter(e => canOpen('host:' + e.id, access) && (!common.includes(e.id) || catalog.some(s => categoryOf(s) === e.id)));
  const group = catalog.filter(s => categoryOf(s) === selection.category);
  // Pin the selected instance even when lifecycle events reorder the catalog.
  const selected = group.find(s => targetOf(s) === selection.viewId);
  const entry = entries.find(e => e.id === selection.category && e.id !== 'plugins');
  const unavailable = !pendingView && !selected && (!!selection.viewId || !entry || !!group.length);
  const category = unavailable ? 'general' : selection.category;
  const title = category === 'plugin' ? t('settings.details') : entries.find(e => e.id === category)?.label;
  const heading = useRef<HTMLHeadingElement>(null);
  const rail = useRef<HTMLElement>(null);
  const scroll = useRef<HTMLDivElement>(null);
  const authority = JSON.stringify(access);
  type ReturnPoint = { selection: typeof selection; query:string; rail:number; scroll:number; authority:string };
  const [previous,setPrevious] = useState<ReturnPoint>();
  const restore = useRef<ReturnPoint | undefined>(undefined);
  const back = () => {
    if (!previous || previous.authority !== authority) return;
    runGuarded(() => {
      restore.current = previous;
      setPrevious(undefined);
      select({...previous.selection});
    });
  };
  useLayoutEffect(()=>{
    if (previous && previous.authority !== authority) setPrevious(undefined);
  }, [authority,previous]);
  useLayoutEffect(() => {
    const point=restore.current;
    if (point) {
      restore.current=undefined;
      setQuery(point.query);
      search.current?.focus();
      queueMicrotask(()=>{
        if (rail.current) rail.current.scrollTop=point.rail;
        if (scroll.current) scroll.current.scrollTop=point.scroll;
      });
      return;
    }
    setQuery('');
    if (selection.category === 'general' && selection.field) {
      const target =
        selection.field === 'language'
          ? '[data-testid="settings-locale-select"]'
          : selection.field === 'developerMode'
            ? '[data-testid="settings-developer-mode-toggle"]'
            : '[role="radio"][aria-checked="true"]';
      scroll.current?.querySelector<HTMLElement>(target)?.focus();
    }
    ref.current?.querySelector<HTMLElement>('[aria-current="page"]')?.scrollIntoView?.({
      block: 'nearest', inline: 'nearest',
    });
  }, [selection]);
  useLayoutEffect(() => {
    if (!unavailable) return;
    setLeavePrompt(null);
    setPrevious(undefined);
    setQuery('');
    select({category: 'general', unavailable: true});
  }, [unavailable, select]);

  const choose = (cat: string, item?: Section, target?: Props['initialTarget'], field?: string) => {
    if (cat === 'plugins') return navigate('host:plugins');
    const same = cat === category && (!item || selected === item);
    const applyChoice = () => {
      if (term) setPrevious({selection, query, authority, rail:rail.current?.scrollTop ?? 0, scroll:scroll.current?.scrollTop ?? 0});
      else setPrevious(undefined);
      if (!same || target || field || selection.unavailable) {
        const next = item ?? catalog.find(s => categoryOf(s) === cat);
        select({ category: cat, viewId: next && targetOf(next), target, field });
      }
      setQuery('');
      if (term && !target?.params?.field && !field) queueMicrotask(() => heading.current?.focus());
    };
    if (!same) {
      runGuarded(applyChoice);
      return;
    }
    applyChoice();
  };
  const related = catalog.filter(s => categoryOf(s) === 'plugin' && s.category === category);
  const results = term ? catalog.flatMap(section => {
    const matches = searchResults(section, term, locale);
    const name = localizeSectionName(t, section.plugin_id, section.plugin_name);
    const named = name.toLowerCase().includes(term);
    if (!matches[0]?.target && named && categoryOf(section).startsWith('section:')) return [];
    if (matches.length) return matches;
    return named ? [{section, target: undefined, label: undefined}] : [];
  }) : [];
  const destinations = hostMatches(term,access,t).filter(item=>entries.some(e=>e.id===item.category));
  const hideDesktopTenantScope = profile === 'desktop' && selected?.scope === 'tenant';
  const scope = selected ? scopeLabel(selected.scope,t) :
    category === 'network' ? t('settings.scope.global') :
    category === 'security' || category === 'inspector' ? t('settings.scope.admin') : t('settings.scope.personal');
  const visible = entries.filter(e => !term || (e.keywords + ' ' + e.label).toLowerCase().includes(term));
  const firstAdmin = visible.find(e => ['security', 'inspector', 'plugins'].includes(e.id));
  const label = (s: Section) => {
    const display = localizeSectionName(t, s.plugin_id, s.plugin_name);
    return catalog.some(other => other !== s && other.plugin_name === s.plugin_name)
      ? display + ' · ' + s.plugin_id : display;
  };
  const link = (s: Section) => <button key={s.plugin_id} type="button" className="btn ghost sm"
    onClick={() => choose(categoryOf(s), s)}>{label(s)}<ArrowUpRight size={12} /></button>;

  return <dialog ref={ref} className="settings-layer" aria-label={t('settings.title')} aria-modal="true"
    onCancel={e => {
      e.preventDefault();
      if (leavePromptRef.current) return;
      if (queryRef.current) {
        setQuery('');
        search.current?.focus();
        return;
      }
      close();
    }}>
    <div className="modal-backdrop" role="presentation" onClick={e => { if (e.target === e.currentTarget) close(); }}>
      <div className="settings-modal" data-testid="settings-modal">
        <aside className="settings-rail" aria-label={t('settings.title')}>
          <span className="settings-rail-title">{t('settings.title')}</span>
          <input ref={search} type="search" className="text-input" value={query} placeholder={t('settings.search')}
            aria-label={t('settings.search')} onChange={e => setQuery(e.target.value)}
            onKeyDown={e => {
              if (e.key === 'Enter' && term && !e.nativeEvent.isComposing) {
                e.preventDefault();
                if (destinations[0]) {
                  choose(destinations[0].category, undefined, undefined, destinations[0].field);
                } else if (results[0]) {
                  choose(categoryOf(results[0].section), results[0].section, results[0].target);
                } else if (visible[0]) {
                  choose(visible[0].id);
                }
              }
            }} />
          <nav ref={rail} className="settings-rail-nav">
            {visible.map(({ id, label, icon: Icon }, i) => <React.Fragment key={id}>
              {id === firstAdmin?.id && i > 0 &&
                <span className="settings-group-title">{t('settings.manage')}</span>}
              <button type="button" className={'settings-rail-btn' + (category === id ? ' active' : '')}
                aria-current={category === id ? 'page' : undefined} data-testid={'settings-cat-' + id}
                onClick={() => choose(id)}>
                <span className="settings-rail-btn-left"><Icon size={14} />{label}</span>
                {id === 'plugins' && <ArrowUpRight size={12} />}
              </button>
            </React.Fragment>)}
            {destinations.map(item=><button key={item.category + ':' + item.field} type="button" className="btn ghost sm"
              onClick={()=>choose(item.category,undefined,undefined,item.field)}>
              {entries.find(e=>e.id===item.category)?.label} / {t(item.title)}<ArrowUpRight size={12}/>
            </button>)}
            {results.map(({section, target, label: field}) => <button key={JSON.stringify([section.plugin_id,target?.params?.field])} type="button"
              className="btn ghost sm" onClick={() => choose(categoryOf(section), section, target)}>
              {field ? label(section) + ' / ' + field : label(section)}<ArrowUpRight size={12} />
            </button>)}
            {!visible.length && !results.length && !destinations.length && <small>{t('settings.noSections')}</small>}
          </nav>
          {(profile !== 'desktop' || developerMode) && (
            <div className="settings-rail-footer">{t('settings.scopeTenant', { tenant: principal?.tenant_id ?? 'default', profile })}</div>
          )}
        </aside>
        <section className="settings-content">
          <header className="settings-content-header">
            <h2 ref={heading} tabIndex={-1}>{title ?? t('settings.details')}</h2>
            {feedback && <span role="status" className="host-settings-feedback">{feedback}</span>}
            <button type="button" className="btn ghost icon-only" aria-label={t('common.close')}
              onClick={close} data-testid="settings-close-btn"><X size={16} /></button>
          </header>
          {identity}
          <div className="settings-content-scroll" ref={scroll} key={category}>
            {previous && previous.authority === authority && <button type="button" className="btn ghost sm"
              onClick={back}>{t('settings.backSearch')}</button>}
            {(!selected || selected.settings_view) && !hideDesktopTenantScope && <small className="settings-row-desc">{scope}</small>}
            {pendingView && <p role="status">{t('common.loading')}</p>}
            {selection.unavailable && <p role="status">{t('settings.destinationUnavailable')}</p>}
            {category === 'general' && <><GeneralSettingsPane /><SlotHost name="settings.section" props={{}} /></>}
            {category === 'notifications' && notificationPreferences &&
              <NotificationSettingsPane preferences={notificationPreferences} />}
            {selected && <>
              {category !== 'plugin' && group.length > 1 && !term && <div className="settings-targets">
                {group.map(s => <button key={s.plugin_id} aria-pressed={s === selected} className={'btn sm ' + (s === selected ? 'primary' : 'ghost')}
                  onClick={() => choose(category, s)}>{label(s)}</button>)}
              </div>}
              {selected === inactiveSection && <p>{t('settings.inactive')}</p>}
              {profile === 'desktop' && selected.plugin_id === 'agistack.cloud-sandbox' &&
                <p className="settings-row-desc">{t('settings.desktop.cloudSandbox')}</p>}
              <UnifiedSettingsAssembler key={generations?.[selected.plugin_id]} section={selected} principal={principal} makeSdk={makeSdk}
                inactive={selected === inactiveSection} canManageConfig={!!access.can_manage_plugins}
                initialTarget={selection.target} onClose={close} registerCloseGuard={registerCloseGuard}
                onNavigateView={navigate} onNotify={onNotify} onRefreshAssembly={onRefreshAssembly} />
              {!!related.length && <details><summary>{t('settings.more')}</summary>{related.map(link)}</details>}
            </>}
            {(category === 'network' || category === 'security' || category === 'inspector') &&
              <SlotEntryBoundary entryId={'settings:' + category}
                key={JSON.stringify(access)} fallback={<div role="alert" className="card">{t('shell.viewIsolated')}</div>}>
                <Suspense fallback={<span role="status">{t('common.loading')}</span>}>
                  {category === 'network' && <NetworkSecurityPane registerCloseGuard={registerCloseGuard}
                    allowed={access.can_manage_network_policy === true} destination={selection}/>}
                  {category === 'security' && <Security access={access} principal={principal} destination={selection} registerCloseGuard={registerCloseGuard}/>}
                  {category === 'inspector' && <Inspector access={access} destination={selection} registerCloseGuard={registerCloseGuard} />}
                </Suspense>
              </SlotEntryBoundary>}
          </div>
        </section>
      </div>
    </div>
    <ConfirmDialog
      open={leavePrompt !== null}
      tone="danger"
      title={t('settings.discardTitle')}
      description={leavePrompt?.message}
      confirmLabel={t('settings.discardConfirm')}
      cancelLabel={t('common.cancel')}
      onCancel={() => setLeavePrompt(null)}
      onConfirm={() => {
        const action = leavePrompt?.proceed;
        setLeavePrompt(null);
        action?.();
      }}
    />
  </dialog>;
}
