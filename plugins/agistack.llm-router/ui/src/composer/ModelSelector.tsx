import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Check, ChevronDown, Cpu, Settings, Sparkles } from 'lucide-react';
import { useI18n, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { useLlmStore } from '../llmStore';
import { denied } from '../llm/access';
import type { ConfigureLlmProviderRequest } from '@agistack/llm-router-contracts/generated/ConfigureLlmProviderRequest';
import type { ConfigureLlmProviderResponse } from '@agistack/llm-router-contracts/generated/ConfigureLlmProviderResponse';
import type { ModelsDevCatalogResponseDto } from '@agistack/llm-router-contracts/generated/ModelsDevCatalogResponseDto';

export interface ModelSelectorProps {
  llmSdk: PluginUiSdk;
  onOpenModelsSettings?: () => void;
}

/** Inline provider/model/AutoBroker popover selector inside the composer bar. */
export function ModelSelector({ llmSdk, onOpenModelsSettings }: ModelSelectorProps) {
  const { t } = useI18n();
  const status = useLlmStore((s) => s.status);
  const fetchStatus = useLlmStore((s) => s.fetchStatus);
  const routes = llmSdk.routes;

  const [popoverOpen, setPopoverOpen] = useState(false);
  const [catalog, setCatalog] = useState<ModelsDevCatalogResponseDto | null>(null);
  const [switching, setSwitching] = useState(false);
  const [feedback, setFeedback] = useState<'denied'|'offline'|'verified'|'unchanged'|'switchFailed'|'changing'>();
  const [confirmed, setConfirmed] = useState(false);
  const loading = useLlmStore(s=>s.loading);
  const permitted = confirmed && !loading && !switching && status?.can_configure === true;
  const scopeVersion = useRef(0);
  useLayoutEffect(() => {
    setConfirmed(false);
    setSwitching(false);
    setFeedback(undefined);
    setCatalog(null);
    return () => { scopeVersion.current++; };
  }, [routes]);
  const containerRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    void fetchStatus(routes);
  }, [fetchStatus, routes]);

  useEffect(() => {
    if (!popoverOpen) return;
    let active = true;
    setConfirmed(false);
    setFeedback(undefined);
    setCatalog(null);
    void fetchStatus(routes).then(current => {
      if (active) setConfirmed(!!current);
    });
    void routes
      .fetch<ModelsDevCatalogResponseDto>('/catalog', { cache: 'no-store' })
      .then((res) => {
        if (active) setCatalog(res);
      })
      .catch(() => {
        // Configured providers from status remain available even if catalog fetch fails.
      });
    const onPointerDown = (event: MouseEvent) => {
      if (containerRef.current && !containerRef.current.contains(event.target as Node)) {
        setPopoverOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        setPopoverOpen(false);
      }
    };
    document.addEventListener('mousedown', onPointerDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      active = false;
      document.removeEventListener('mousedown', onPointerDown);
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [popoverOpen, routes, fetchStatus]);

  const scope = t('models.selector.globalScope');
  const label = !status
    ? t('models.selector.unconfirmed')
    : status.provider === 'auto'
      ? 'AutoBroker'
      : status.provider === 'local'
        ? t('models.selector.localEcho')
        : status.model_name || status.model;
  const Icon = status?.provider === 'auto' ? Sparkles : Cpu;

  const configuredProviders = (() => {
    if (catalog) {
      return catalog.providers.filter(
        (p) =>
          p.id !== 'auto' &&
          p.id !== 'local' &&
          (p.active || p.configured || status?.configured_providers?.includes(p.id)),
      );
    }
    return (status?.configured_providers ?? [])
      .filter((id) => id !== 'auto' && id !== 'local')
      .map((id) => ({
        id,
        name: id,
        default_model_id: status?.provider === id ? status.model : '',
        active: status?.provider === id,
      }));
  })();

  const handleSelectModel = async (providerId: string, modelId?: string) => {
    if (!permitted || useLlmStore.getState().status?.can_configure !== true || providerId===status?.provider) return;
    const version = scopeVersion.current;
    setSwitching(true);
    setFeedback('changing');
    try {
      const payload: ConfigureLlmProviderRequest = {
        provider_id: providerId,
        api_key: null,
        base_url: null,
        model: modelId?.trim() || null,
        activate: true,
      };
      const result = await routes.fetch<ConfigureLlmProviderResponse>('/configure', {
        method: 'POST',
        body: JSON.stringify(payload),
      });
      if (version !== scopeVersion.current) return;
      if (!result.ok) {
        setFeedback('switchFailed');
        return;
      }
      useLlmStore.getState().applyConfigureResult(result);
      void useLlmStore.getState().notifyChanged(routes);
      setPopoverOpen(false);
    } catch (error) {
      if (version !== scopeVersion.current) return;
      const revoked = denied(error);
      setConfirmed(false);
      if (revoked) {
        useLlmStore.setState(s => ({status:s.status && {...s.status,can_configure:false}}));
        setFeedback('denied');
      }
      // A lost acknowledgement is never grounds for a second write.
      const current = await useLlmStore.getState().notifyChanged(routes);
      if (version !== scopeVersion.current) return;
      if (revoked) {
        useLlmStore.setState(s=>({status:s.status && {...s.status,can_configure:false}}));
        return;
      }
      setConfirmed(!!current);
      // Without the catalog we requested this provider's default, not a
      // specific model ID. The host resolves that default during activation.
      const selected = current?.provider === providerId && !!current.model?.trim() &&
        (providerId === 'auto' || !modelId || current.model === modelId);
      setFeedback(!current ? 'offline' : selected ? 'verified' : 'unchanged');
    } finally {
      if (version === scopeVersion.current) setSwitching(false);
    }
  };

  return (
    <div ref={containerRef} className="model-selector-wrap">
      <button
        type="button"
        className="model-selector-trigger"
        data-testid="composer-model-selector"
        aria-label={`${scope} · ${label}`}
        aria-haspopup="listbox"
        aria-expanded={popoverOpen}
        title={`${scope} · ${status ? `${status.provider_name} / ${status.model}` : label}`}
        onClick={() => setPopoverOpen((open) => !open)}
      >
        <Icon size={13} className="model-selector-icon" aria-hidden="true" />
        <span className="model-selector-label">{label}</span>
        <ChevronDown size={11} className="model-selector-chevron" aria-hidden="true" />
      </button>

      {popoverOpen && (
        <div
          className="model-selector-popover"
          data-testid="composer-model-popover"
          role="listbox"
          aria-label={scope}
        >
          <div className="model-selector-scope">
            <strong>{scope} · {label}</strong>
            {' '}{t('models.selector.scope')}
          </div>
          {feedback ? (
            <div role="status" className="model-selector-scope">{t(`models.selector.${feedback}`)}</div>
          ) : !permitted && (
            <div role="status" className="model-selector-scope">
              {loading ? t('models.selector.checking') : status?.can_configure === false
                ? t('models.selector.readOnly') : t('models.selector.unknown')}
            </div>
          )}
          <button
            type="button"
            role="option"
            aria-selected={status?.provider === 'auto'}
            className={`model-selector-option ${status?.provider === 'auto' ? 'active' : ''}`}
            disabled={!permitted || status?.provider==='auto'}
            onClick={() => void handleSelectModel('auto', 'auto')}
          >
            <span className="model-selector-option-copy">
              <Sparkles size={13} aria-hidden="true" />
              <span>
                <strong>AutoBroker</strong>
                <small>{t('models.selector.autoBrokerDesc')}</small>
              </span>
            </span>
            {status?.provider === 'auto' && <Check size={13} aria-hidden="true" />}
          </button>

          <div className="model-selector-section-label">
            {t('models.selector.configuredSection')}
          </div>

          {configuredProviders.length === 0 ? (
            <div className="model-selector-empty">{t('models.selector.noProviders')}</div>
          ) : (
            configuredProviders.map((provider) => {
              const active = status?.provider === provider.id;
              const modelId =
                active && status?.model ? status.model : provider.default_model_id || '';
              return (
                <button
                  key={provider.id}
                  type="button"
                  role="option"
                  aria-selected={active}
                  className={`model-selector-option ${active ? 'active' : ''}`}
                  disabled={!permitted || active}
                  onClick={() => void handleSelectModel(provider.id, modelId || undefined)}
                >
                  <span className="model-selector-option-copy">
                    <Cpu size={13} aria-hidden="true" />
                    <span>
                      <strong>{provider.name}</strong>
                      {modelId && <small className="mono">{modelId}</small>}
                    </span>
                  </span>
                  {active && <Check size={13} aria-hidden="true" />}
                </button>
              );
            })
          )}

          {onOpenModelsSettings && (
            <div className="model-selector-footer">
              <button
                type="button"
                className="model-selector-manage-btn"
                data-testid="composer-model-manage-btn"
                onClick={() => {
                  setPopoverOpen(false);
                  onOpenModelsSettings();
                }}
              >
                <Settings size={12} aria-hidden="true" />
                <span>{t('models.selector.manageModels')}</span>
              </button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
