// @vitest-environment jsdom
import '@testing-library/jest-dom/vitest';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';

import type { MarketPluginSummaryDto } from '@/generated/MarketPluginSummaryDto';
import type { PluginInspectDto } from '@/generated/PluginInspectDto';
import { localeRuntime } from '@/i18n/localeRuntime';
import { MarketPluginIcon, isSafeIconUrl } from './MarketPluginIcon';
import { PluginMarketTab } from './PluginMarketTab';

const officialItem: MarketPluginSummaryDto = {
  id: 'agistack.llm-router',
  name: 'LLM Providers & Models.dev Catalog',
  version: '0.3.2',
  description: 'Configure any models.dev provider with just an API key, plus Ollama, custom gateways, and Agent-First AutoBroker.',
  locales: {},
  author: 'AGI Stack',
  category: 'models',
  kind: 'wasm_module',
  keywords: ['llm', 'models'],
  index_id: 'agistack-github',
  engine_range: '^0.3.0',
  platforms: ['*'],
  stars: 42,
  forks: 4,
  homepage: null,
  repository: null,
  icon_url: null,
  updated_at: '2026-12-24T00:00:00Z',
  versions: [],
  install_spec: 'agistack.llm-router@0.3.2',
  installed: false,
  installed_version: null,
  update_available: false,
  compatibility: null,
};

const inspectReport: PluginInspectDto = {
  ...officialItem,
  package_sha256: 'b'.repeat(64),
  signer_key_id: '59bd41e38fbcfd96a988853575e5a3e8',
  trusted: true,
  requires_publisher_trust: false,
  provides: [],
  dependencies: [],
  permissions_required: [],
  declared_permissions: [],
  declared_tools: ['list_models'],
  declared_routes: [],
  declared_ui_views: [],
  declared_ui_slots: [],
  has_skills: false,
  has_workflows: false,
  has_rules: false,
  has_ui_assets: true,
  entries_valid: true,
  entry_error: null,
  compatibility: {
    state: 'compatible',
    host_api_version: '0.3.0',
    required_engine: '^0.3.0',
    current_platform: 'linux-x86_64',
    reason: null,
  },
  added_permissions: [],
  removed_permissions: [],
  readme_markdown: '# LLM Router\n\n' + 'Line detail\n'.repeat(40),
  config_schema: null,
};

afterEach(() => {
  cleanup();
  localeRuntime.setLocale('en');
  vi.restoreAllMocks();
});

describe('PluginMarket UX: detail visibility, icons, and official catalog localization', () => {
  it('validates safe icon URLs and falls back cleanly on missing or failed images', () => {
    expect(isSafeIconUrl('https://cdn.example/icon.png', false)).toBe(true);
    expect(isSafeIconUrl('https://cdn.example/icon.png', true)).toBe(false);
    expect(isSafeIconUrl('http://insecure.example/icon.png', false)).toBe(false);
    expect(isSafeIconUrl('javascript:alert(1)', false)).toBe(false);
    expect(isSafeIconUrl('data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=', true)).toBe(true);

    const { container, rerender } = render(
      <MarketPluginIcon iconUrl={null} category="models" kind="wasm_module" local={false} />,
    );
    expect(container.querySelector('img')).toBeNull();
    expect(screen.getByTestId('market-plugin-icon-fallback')).toBeInTheDocument();

    rerender(
      <MarketPluginIcon
        iconUrl="https://cdn.example/broken-icon.png"
        category="models"
        kind="wasm_module"
        local={false}
      />,
    );
    const img = container.querySelector('img')!;
    expect(img).not.toBeNull();
    fireEvent.error(img);
    expect(container.querySelector('img')).toBeNull();
    expect(screen.getByTestId('market-plugin-icon-fallback')).toBeInTheDocument();
  });

  it('auto-scrolls, focuses, renders semantic detail card with readable README, and closes on Escape', async () => {
    const scrollIntoView = vi.fn();
    Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', {
      value: scrollIntoView,
      configurable: true,
    });
    const onInspect = vi.fn().mockResolvedValue(inspectReport);

    render(
      <PluginMarketTab
        market={{
          items: [officialItem],
          categories: ['models'],
          total: 1,
          page: 1,
          page_size: 24,
          warnings: [],
        }}
        packs={[]}
        query=""
        category="all"
        sort="relevance"
        loading={false}
        onQueryChange={vi.fn()}
        onCategoryChange={vi.fn()}
        onSortChange={vi.fn()}
        onSearch={vi.fn()}
        onInspect={onInspect}
        onListVersions={() => new Promise(() => {})}
        onInstall={vi.fn()}
        onUpdate={vi.fn()}
      />,
    );

    const card = screen.getByTestId('market-card-agistack.llm-router');
    expect(within(card).getByTestId('market-plugin-icon-fallback')).toBeInTheDocument();

    const opener = within(card).getByRole('button', { name: /Details/i });
    fireEvent.click(opener);

    const detail = await screen.findByTestId('plugin-detail-card');
    expect(detail.tagName).toBe('SECTION');
    expect(detail).toHaveAttribute('aria-labelledby', 'plugin-detail-heading');
    expect(within(detail).getByRole('heading', { level: 3 })).toHaveTextContent(
      'LLM Providers & Models.dev Catalog',
    );
    expect(within(detail).getByTestId('market-plugin-icon-fallback')).toBeInTheDocument();
    expect(detail.querySelector('.plugin-detail-readme')).not.toBeNull();
    expect(detail.querySelector('pre.plugin-detail-readme')).toBeNull();
    await waitFor(() => {
      expect(scrollIntoView).toHaveBeenCalledWith({ behavior: 'smooth', block: 'nearest' });
      expect(document.activeElement).toBe(detail);
    });

    fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => {
      expect(screen.queryByTestId('plugin-detail-card')).toBeNull();
      expect(opener).toHaveFocus();
    });
    vi.stubGlobal('matchMedia', vi.fn(() => ({matches:true})));
    try {
      scrollIntoView.mockClear();
      fireEvent.click(opener);
      const next = await screen.findByTestId('plugin-detail-card');
      expect(scrollIntoView).not.toHaveBeenCalledWith(expect.objectContaining({behavior:'smooth'}));
      fireEvent.click(within(next).getByRole('button',{name:'Close'}));
      expect(opener).toHaveFocus();
    } finally { vi.unstubAllGlobals(); }
  });

  it('localizes official first-party plugins in zh-CN while keeping custom metadata intact', () => {
    localeRuntime.setLocale('zh-CN');
    const customItem: MarketPluginSummaryDto = {
      ...officialItem,
      id: 'agistack.mcp',
      name: 'MCP Client Manager',
      description: 'Custom updated MCP description',
      category: 'integrations',
    };

    render(
      <PluginMarketTab
        market={{
          items: [officialItem, customItem],
          categories: ['models', 'integrations'],
          total: 2,
          page: 1,
          page_size: 24,
          warnings: [],
        }}
        packs={[]}
        query=""
        category="all"
        sort="relevance"
        loading={false}
        onQueryChange={vi.fn()}
        onCategoryChange={vi.fn()}
        onSortChange={vi.fn()}
        onSearch={vi.fn()}
        onInspect={vi.fn()}
        onInstall={vi.fn()}
        onUpdate={vi.fn()}
      />,
    );

    const llmCard = screen.getByTestId('market-card-agistack.llm-router');
    expect(llmCard).toHaveTextContent('模型供应商与目录');
    expect(llmCard).toHaveTextContent('Agent-First 自动路由');

    const mcpCard = screen.getByTestId('market-card-agistack.mcp');
    expect(mcpCard).toHaveTextContent('MCP 客户端管理');
    expect(mcpCard).toHaveTextContent('Custom updated MCP description');
  });
});

describe('signed distribution offers', () => {
  const ids = ['agistack.plan-todo', 'agistack.subagent-team'];
  const items = ids.map(id => ({ ...officialItem, id, install_spec: id, name: id }));
  const pack = {
    id: ids[0], name: 'Plans and teamwork',
    description: 'Track a plan and delegate tasks to a team of agents.',
    category: 'bundle', plugin_ids: ids, installed_count: 0, total_count: ids.length,
  };
  const market = { items, total: 2, page: 1, page_size: 24, categories: [], warnings: [] };
  const specs = ['pack:' + pack.id];
  const plan = {
    requested: specs, plan_sha256: 'b'.repeat(64), unresolved: [], to_install_count: 2,
    steps: ids.map(plugin_id => ({
      plugin_id, name: plugin_id, version: '0.3.2', runtime_kind: 'wasm_module',
      already_installed: false, required_by: [], permissions: ['storage:kv:self'],
      permissions_optional: ['ui:notify'], official: true,
    })),
  };

  function props() {
    return {
      market, packs: [pack], query: '', category: 'all', sort: 'relevance' as const,
      loading: false, canManageGrants: true, onQueryChange: vi.fn(), onCategoryChange: vi.fn(),
      onSortChange: vi.fn(), onSearch: vi.fn(), onInspect: vi.fn(), onInstall: vi.fn(),
      onUpdate: vi.fn(), onPlanInstall: vi.fn().mockResolvedValue(plan),
      onBatchInstall: vi.fn().mockResolvedValue(undefined),
    };
  }

  it('uses the signed automations root and its takeover review instead of batch approval', async () => {
    const options = props();
    const root = 'agistack.automations';
    const plugins = [root, 'agistack.orchestration', 'agistack.workflows'];
    const releases = plugins.map(id => ({ ...officialItem, id, name: id, install_spec: id }));
    render(<PluginMarketTab {...options} market={{ ...market, items: releases, total: releases.length }}
      packs={[{ ...pack, id: root, plugin_ids: plugins, total_count: plugins.length }]} />);
    expect(screen.queryByTestId('market-bundle')).toBeNull();
    expect(screen.getByTestId('market-card-' + plugins[1])).not.toBeVisible();
    fireEvent.click(screen.getByTestId('market-install-' + root));
    await waitFor(() => expect(options.onInspect).toHaveBeenCalledWith(root));
    expect(options.onPlanInstall).not.toHaveBeenCalled();
  });

  it('respects paused writes for grouped installation', () => {
    render(<PluginMarketTab {...props()} writesPaused />);
    expect(within(screen.getByTestId('market-bundle')).getByRole('button', {
      name: 'Review and install together',
    })).toBeDisabled();
  });

  it('offers one review, resets grants on cancel and submits only the chosen member at the reviewed digest', async () => {
    localeRuntime.setLocale('zh-CN');
    const options = props();
    render(<PluginMarketTab {...options} />);
    expect(screen.queryByTestId('market-starter-packs')).toBeNull();
    const bundle = screen.getByTestId('market-bundle');
    expect(bundle).toHaveTextContent('计划与团队协作');
    expect(screen.getByText('插件（1）')).toBeVisible();
    expect(screen.getByTestId('market-card-' + ids[0])).not.toBeVisible();
    const action = within(bundle).getByRole('button', { name: '查看权限并一起安装' });
    fireEvent.click(action);
    const grants = await screen.findAllByTestId('notification-grant');
    expect(options.onPlanInstall).toHaveBeenCalledWith(specs);
    expect(options.onBatchInstall).not.toHaveBeenCalled();
    expect(grants).toHaveLength(2);
    expect(grants[0]).not.toBeChecked();
    fireEvent.click(grants[0]);
    fireEvent.click(action);
    expect(screen.queryByTestId('pack-install-plan-preview')).toBeNull();
    fireEvent.click(action);
    const reopened = await screen.findAllByTestId('notification-grant');
    expect(reopened[0]).not.toBeChecked();
    fireEvent.click(reopened[1]);
    fireEvent.click(screen.getByRole('button', { name: /确认安装/ }));
    await waitFor(() => expect(options.onBatchInstall).toHaveBeenCalledExactlyOnceWith(
      specs, plan.plan_sha256, [ids[1]],
    ));
  });

  it('retains single actions under details, direct search, custom sources, and existing installations', async () => {
    const options = props();
    const { rerender } = render(<PluginMarketTab {...options} />);
    fireEvent.click(screen.getByText('View or install separately'));
    fireEvent.click(screen.getByTestId('market-install-' + ids[1]));
    await waitFor(() => expect(options.onInspect).toHaveBeenCalledWith(ids[1]));
    expect(options.onPlanInstall).not.toHaveBeenCalled();
    rerender(<PluginMarketTab {...options} query="team" />);
    expect(screen.queryByTestId('market-bundle')).toBeNull();
    expect(screen.getByTestId('market-install-' + ids[0])).toBeVisible();
    rerender(<PluginMarketTab {...options} market={{ ...market, items: items.map(item => ({ ...item, index_id: 'other' })) }} />);
    expect(screen.queryByTestId('market-bundle')).toBeNull();
    const installed = { ...items[0], installed: true, update_available: true };
    rerender(<PluginMarketTab {...options} packs={[{ ...pack, installed_count: 1 }]}
      market={{ ...market, items: [installed, items[1]] }} />);
    expect(screen.queryByTestId('market-bundle')).toBeNull();
    fireEvent.click(screen.getByTestId('market-install-' + ids[0]));
    await waitFor(() => expect(options.onInspect).toHaveBeenLastCalledWith(ids[0] + '@' + installed.version));
  });
});
