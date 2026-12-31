import { scopeLabel } from './settings/destinations';
import { PresetField, SidecarStatus } from './SidecarSettings';
import { localizeSectionName } from '@/host/layout/viewLabels';
import React, { useLayoutEffect, useRef, useState } from 'react';
import { Eye, EyeOff, RotateCcw, Save } from 'lucide-react';
import { ConfirmDialog } from '@agistack/ui-primitives';

import { useSettingsDraft, type SaveSettings } from '@/host/useSettingsDraft';
import type { PluginSettingsTarget } from '@/host/PluginUiSdk';
import type { ConfigSnapshot } from '@/services/hostApiClient';
import { useI18n } from '@/i18n/localeRuntime';

interface JsonSchemaProperty {
  type?: string;
  title?: string;
  description?: string;
  enum?: string[];
  minimum?: number;
  maximum?: number;
  default?: unknown;
  'x-secret-scope'?: string[];
}

interface UiFieldMeta {
  allow_custom?: boolean;
  legacy_only?: boolean;
  hidden?: boolean;
  advanced?: boolean;
  label?: string;
  help?: string;
  widget?: string;
  placeholder?: string;
  visible_when?: { field: string; equals: string | boolean | number };
  confirm_value?: string;
  confirm_help?: string;
  option_labels?: Record<string, string>;
  translations?: Record<string, Pick<UiFieldMeta,'label' | 'help' | 'confirm_help' | 'option_labels'>>;
}

export interface SchemaSettingsRendererProps {
  canManageMcp?: boolean;
  routes?: Pick<import('@agistack/plugin-ui-sdk').PluginUiSdk['routes'],'fetch'>;
  drafts?: import('@agistack/plugin-ui-sdk').DraftAccess;
  pluginId: string;
  pluginName: string;
  description?: string;
  scope?: string;
  schema: Record<string, unknown> | null;
  uiSchema: Record<string, unknown>;
  secretFields: string[];
  value: Record<string, unknown>;
  revision?: number;
  onSave: SaveSettings;
  onReload?: () => Promise<ConfigSnapshot>;
  extraActions?: React.ReactNode;
  patchRevision?: number;
  registerCloseGuard?: (guard: () => boolean | string) => () => void;
  readOnly?: boolean;
  focusTarget?: PluginSettingsTarget;
}

/**
 * Generic Schema-driven Settings Form rendered by the Host Settings Assembler
 * for any active plugin (`native_module`, `wasm_js`, `mcp`, or `declarative`).
 *
 * Supports string, enum select, password secret fields (`[REDACTED]` aware),
 * macOS-style boolean toggle switches, numeric bounds, per-field Overridden
 * badges with Reset to schema default, and JSON fallback.
 */
export function SchemaSettingsRenderer({
  pluginId, drafts, routes, canManageMcp,
  pluginName,
  description,
  scope,
  schema,
  uiSchema,
  secretFields,
  value,
  revision,
  onSave, onReload,
  extraActions,
  registerCloseGuard, patchRevision, readOnly, focusTarget,
}: SchemaSettingsRendererProps): React.JSX.Element {
  const { t, locale } = useI18n();
  const fieldMeta = (key: string) => {
    const meta = (uiSchema[key] as UiFieldMeta | undefined) ?? {};
    return { ...meta, ...meta.translations?.[locale] };
  };
  const translated = (uiSchema.translations as Record<string, {description?: unknown}> | undefined)?.[locale];
  const summary = typeof translated?.description === 'string' ? translated.description : description;
  const form = useRef<HTMLFormElement>(null);
  useLayoutEffect(() => {
    const focusField = focusTarget?.params?.field;
    if (!focusField) return;
    const controls = form.current?.querySelectorAll<HTMLElement>('[data-setting]');
    const all = Array.from(controls ?? []);
    const control = all.find(el => el.dataset.setting === focusField);
    const parent = fieldMeta(focusField).visible_when?.field;
    (control ?? all.find(el => el.dataset.setting === parent))?.focus();
  }, [focusTarget]);
  const [revealed, setRevealed] = useState<Record<string, boolean>>({});
  const [advanced, setAdvanced] = useState(false);
  const [needsProgram, setNeedsProgram] = useState(false);
  const [pendingConfirm, setPendingConfirm] = useState<React.ReactNode>(null);
  const propsMap =
    schema && typeof schema.properties === 'object' && schema.properties !== null
      ? (schema.properties as Record<string, JsonSchemaProperty>)
      : null;

  // Only named primitive fields in the authenticated schema are eligible.
  const safeFields = new Map(Object.entries(propsMap ?? {}).flatMap(([key,prop]) => {
    if (!prop.type || !['boolean','number','integer','string'].includes(prop.type) ||
        secretFields.includes(key) || fieldMeta(key).widget === 'password' ||
        /secret|password|token|credential|api[_-]?key|authorization|cookie|private[_-]?key|headers|arguments|^args$|^env$/i.test(key)) return [];
    return [[key,prop.type] as const];
  }));
  const { baseValue, draft, setDraft, rawJson, setRawJson, dirty, saving, verify, error, notice, submit, reconcile, protectedDraft } =
    useSettingsDraft(pluginId, value, revision, !propsMap, onSave, patchRevision, onReload, readOnly ? undefined : drafts, safeFields);
  const hiddenBy = (key: string) => {
    const gate = fieldMeta(key).visible_when;
    if (!gate || !propsMap || !Object.hasOwn(propsMap, gate.field)) return;
    const parent = propsMap[gate.field]!;
    const value = draft[gate.field] ?? parent.default ?? parent.enum?.[0];
    return value !== gate.equals ? gate : undefined;
  };
  const target = focusTarget?.params?.field;
  const hint = target && propsMap && Object.hasOwn(propsMap, target) ? hiddenBy(target) : undefined;
  const labelOf = (name:string) => fieldMeta(name).label ?? propsMap?.[name]?.title ?? name;
  // A denied save unmounts this editor. Remove its guard in that same commit
  // so the replacement alert is never blocked by a discarded secret draft.
  useLayoutEffect(() => registerCloseGuard?.(() => (saving ? false : dirty && !protectedDraft ? t('settings.leave') : true)),
    [registerCloseGuard, saving, dirty, protectedDraft, t]);

  // Remember only the non-secret context in which a replacement was entered.
  // A conflict merge may change that context even without an input event.
  const typedScopes = useRef(new Map<string, string>());
  const secretScope = (key: string, config: Record<string, unknown>) => {
    const fields = propsMap?.[key]?.['x-secret-scope'];
    return Array.isArray(fields) ? JSON.stringify(fields.map(field => config[field])) : undefined;
  };
  const moved = Object.keys(propsMap ?? {}).find(key => {
    if (!draft[key]) return false;
    const destination = secretScope(key, draft);
    if (!destination) return false;
    return destination !== (draft[key] === '[REDACTED]' ? secretScope(key, baseValue) : typedScopes.current.get(key));
  });
  const movedLabel = moved && (fieldMeta(moved).label ?? propsMap?.[moved]?.title ?? moved);

  const handleSubmit = (e: React.FormEvent): void => {
    e.preventDefault();
    if (readOnly || saving || verify || moved) return;
    const changes = Object.keys(propsMap ?? {}).flatMap(key => {
      const meta = fieldMeta(key);
      if (!meta.confirm_value || draft[key] !== meta.confirm_value || draft[key] === baseValue[key]) return [];
      const previous = String(baseValue[key] ?? propsMap?.[key]?.default ?? '');
      const from = meta.option_labels?.[previous];
      const to = meta.option_labels?.[meta.confirm_value] ?? meta.confirm_value;
      const field = meta.label ?? propsMap?.[key]?.title ?? key;
      return [<div key={key}>
        <strong>{field}</strong>
        <div>{from ? `${from} → ${to}` : t('settings.confirmField', {field, value:to})}</div>
        {meta.confirm_help && <p>{meta.confirm_help}</p>}
      </div>];
    });
    if (changes.length) {
      setPendingConfirm(changes);
      return;
    }
    setRevealed({});
    void submit();
  };

  const renderFieldHeader = (
    key: string,
    label: string,
    prop: JsonSchemaProperty,
    current: unknown,
  ): React.JSX.Element => {
    const hasDefault = prop.default !== undefined;
    const isOverridden =
      hasDefault && current !== undefined && JSON.stringify(current) !== JSON.stringify(prop.default);

    return (
      <span className="schema-field-head">
        <span style={{ fontWeight: 500 }}>{label}</span>
        {isOverridden && (
          <span className="schema-override-group">
            <span className="pill warn">{t('common.overridden')}</span>
            <button
              type="button"
              className="btn ghost icon-only"
              title={`${t('common.reset')} ${label}`}
              aria-label={`${t('common.reset')} ${label}`}
              onClick={() => setDraft((prev) => ({ ...prev, [key]: prop.default }))}
            >
              <RotateCcw size={11} />
            </button>
          </span>
        )}
      </span>
    );
  };

  const customProgram = uiSchema.status_path === '/status' && Object.keys(propsMap ?? {}).some(key => {
    const meta = fieldMeta(key);
    const selected = draft[key];
    return meta.allow_custom && meta.option_labels && typeof selected === 'string' &&
      !!selected && !Object.hasOwn(meta.option_labels,selected);
  });
  const advancedField = (key:string) => fieldMeta(key).advanced === true &&
    !baseValue[key] && !draft[key] && target !== key && !needsProgram && !customProgram;
  const offerAdvanced = propsMap && Object.keys(propsMap).some(key=>advancedField(key) && !hiddenBy(key));
  return (
    <form ref={form}
      className="card"
      data-testid={`schema-settings-${pluginId}`}
      onSubmit={(e) => void handleSubmit(e)}
      style={{ display: 'flex', flexDirection: 'column', gap: 10 }}
    >
      <div className="card-title">
        <span>{localizeSectionName(t, pluginId, pluginName)}</span>
        <div style={{ display: 'flex', gap: 6, alignItems: 'center' }}>
          {scope && (
            <span className="pill" style={{ fontSize: 11 }}>
              {scopeLabel(scope,t)}
            </span>
          )}
        </div>
      </div>

      {summary && (
        <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>{summary}</div>
      )}

      {hint && target && <div role="status" className="settings-row-desc">
        {t('settings.conditional', {parent: labelOf(hint.field), field: labelOf(target),
          option:fieldMeta(hint.field).option_labels?.[String(hint.equals)] ?? String(hint.equals)})}
      </div>}
      {!readOnly && routes && uiSchema.status_path === '/status' &&
        <SidecarStatus routes={routes} pluginId={pluginId} revision={revision} saving={saving}
          canReconnect={canManageMcp && !dirty && !verify && uiSchema.reconnect_path === '/reconnect'}
          onNeedsProgram={setNeedsProgram}/>}
      {!readOnly && offerAdvanced && <button className="btn ghost sm" type="button" aria-expanded={advanced}
        onClick={()=>setAdvanced(prev=>!prev)}>{t('settings.advancedOptions')}</button>}
      <fieldset disabled={saving || readOnly} style={{ border: 0, padding: 0, margin: 0, minWidth: 0 }}>
        {propsMap ? (
          <div
            style={{
              display: 'grid',
              gridTemplateColumns: 'repeat(auto-fit, minmax(220px, 1fr))',
              gap: 12,
            }}
          >
            {Object.entries(propsMap).map(([key, prop]) => {
              const uiMeta = fieldMeta(key);
              if (uiMeta.hidden) return null;
              if (uiMeta.legacy_only && !baseValue[key] && !draft[key]) return null;
              if (hiddenBy(key) || (!advanced && advancedField(key))) return null;
              const label = uiMeta.label ?? prop.title ?? key;
              const isSecret = secretFields.includes(key) || uiMeta.widget === 'password';
              const current = draft[key];

              if (prop.type === 'boolean') {
                const checked = Boolean(current);
                return (
                  <div key={key} className="schema-bool-row">
                    <div className="schema-bool-meta">
                      {renderFieldHeader(key, label, prop, current)}
                      {uiMeta.help && (
                        <span style={{ fontSize: 11, color: 'var(--text-muted)' }}>
                          {uiMeta.help}
                        </span>
                      )}
                    </div>
                    <label className="toggle-switch toggle-switch-labeled">
                      <input
                        aria-label={label} data-setting={key}
                        type="checkbox"
                        checked={checked}
                        onChange={(e) =>
                          setDraft((prev) => ({ ...prev, [key]: e.target.checked }))
                        }
                      />
                      <span className="toggle-track" aria-hidden="true">
                        <span className="toggle-thumb" />
                      </span>
                    </label>
                  </div>
                );
              }

              if (!isSecret && prop.type === 'string' && !prop.enum && uiMeta.allow_custom === true && uiMeta.option_labels) {
                return <div key={key} style={{display:'flex',flexDirection:'column',gap:4,fontSize:12}}>
                  {renderFieldHeader(key, label, prop, current)}
                  <PresetField name={key} label={label} value={String(current ?? prop.default ?? '')}
                    options={uiMeta.option_labels} change={next => setDraft(prev => ({ ...prev, [key]:next }))}/>
                  {uiMeta.help && <small>{uiMeta.help}</small>}
                </div>;
              }
              if (Array.isArray(prop.enum) && prop.enum.length > 0) {
                return (
                  <label
                    key={key}
                    style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}
                  >
                    {renderFieldHeader(key, label, prop, current)}
                    <select
                      aria-label={label} data-setting={key}
                      className="select-input"
                      value={String(current ?? prop.enum[0] ?? '')}
                      onChange={(e) => setDraft((prev) => ({ ...prev, [key]: e.target.value }))}
                    >
                      {prop.enum.map((opt) => (
                        <option key={opt} value={opt}>
                          {uiMeta.option_labels?.[opt] ?? opt}
                        </option>
                      ))}
                    </select>
                    {uiMeta.help && (
                      <span style={{ fontSize: 11, color: 'var(--text-muted)' }}>{uiMeta.help}</span>
                    )}
                  </label>
                );
              }

              if (prop.type === 'integer' || prop.type === 'number') {
                return (
                  <label
                    key={key}
                    style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}
                  >
                    {renderFieldHeader(key, label, prop, current)}
                    <input
                      aria-label={label} data-setting={key}
                      type="number"
                      className="text-input"
                      min={prop.minimum}
                      max={prop.maximum}
                      step={prop.type === 'integer' ? 1 : 'any'}
                      value={current === undefined || current === null ? '' : String(current)}
                      onChange={(e) => {
                        const raw = e.target.value;
                        const parsed =
                          prop.type === 'integer' ? parseInt(raw, 10) : parseFloat(raw);
                        setDraft((prev) => ({
                          ...prev,
                          [key]: Number.isNaN(parsed) ? 0 : parsed,
                        }));
                      }}
                    />
                    {uiMeta.help && (
                      <span style={{ fontSize: 11, color: 'var(--text-muted)' }}>{uiMeta.help}</span>
                    )}
                  </label>
                );
              }

              return (
                <label
                  key={key}
                  style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}
                >
                  {renderFieldHeader(key, label, prop, current)}
                  <div style={{ display: 'flex', gap: 4 }}>
                    <input
                      aria-label={label} data-setting={key}
                      type={isSecret && !revealed[key] ? 'password' : 'text'}
                      autoComplete={isSecret ? 'new-password' : 'off'}
                      spellCheck={false}
                      className="text-input"
                      style={{ flex: 1 }}
                      placeholder={
                        isSecret ? 'Enter secret (stored encrypted)' : (uiMeta.placeholder ?? '')
                      }
                      value={String(current ?? '')}
                      onChange={e => {
                        const next = e.currentTarget.value;
                        const destination = secretScope(key, draft);
                        if (destination) typedScopes.current.set(key, destination);
                        setDraft(prev => ({ ...prev, [key]: next }));
                      }}
                    />
                    {isSecret && (
                      <button
                        type="button"
                        className="btn ghost sm"
                        aria-label={`Toggle visibility for ${label}`}
                        onClick={() =>
                          setRevealed((prev) => ({ ...prev, [key]: !prev[key] }))
                        }
                      >
                        {revealed[key] ? <EyeOff size={12} /> : <Eye size={12} />}
                      </button>
                    )}
                  </div>
                  {uiMeta.help && (
                    <span style={{ fontSize: 11, color: 'var(--text-muted)' }}>{uiMeta.help}</span>
                  )}
                </label>
              );
            })}
          </div>
        ) : (
          <textarea
            aria-label={`JSON settings for ${pluginId}`}
            className="text-input mono"
            rows={5}
            value={rawJson}
            onChange={(e) => setRawJson(e.target.value)}
          />
        )}

      </fieldset>
      {movedLabel && !verify && <div role="alert" className="pill warn" style={{ whiteSpace: 'normal' }}>
        {t('settings.secretScope', { field: movedLabel })}
      </div>}
      {error && <div role="alert" className="pill err" style={{ whiteSpace: 'normal' }}>{error}</div>}
      {notice && <div role="status" className="pill neutral" style={{ whiteSpace: 'normal' }}>{notice}</div>}
      {verify && (
        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
          <button type="button" className="btn sm" disabled={saving} onClick={() => void reconcile(true)}>
            {t('settings.merge')}
          </button>
          <button type="button" className="btn ghost sm" disabled={saving} onClick={() => void reconcile(false)}>
            {t('settings.discard')}
          </button>
        </div>
      )}

      <div style={{ display: 'flex', gap: 8, alignItems: 'center', flexWrap: 'wrap' }}>
        <button type="submit" className="btn primary sm" disabled={readOnly || !dirty || saving || verify || !!moved}>
          <Save size={12} />
          {saving ? t('common.saving') : t('settings.saveButton')}
        </button>
        {protectedDraft && !verify && <button type="button" className="btn ghost sm" disabled={saving}
          onClick={()=>void reconcile(false)}>{t('settings.discard')}</button>}
        {extraActions}
      </div>
      <details style={{ fontSize: 12, color: 'var(--text-muted)' }}>
        <summary style={{ cursor: 'pointer' }}>{t('settings.details')}</summary>
        <code style={{ userSelect:'all', overflowWrap:'anywhere' }}>{pluginId}</code>
        {Object.keys(propsMap ?? {}).map(name => <div key={name}>
          {labelOf(name)} · <code style={{userSelect:'all'}}>{name}</code>
        </div>)}
      </details>
      <ConfirmDialog
        open={pendingConfirm !== null}
        tone="danger"
        title={t('settings.confirmFieldTitle')}
        description={pendingConfirm ?? undefined}
        confirmLabel={t('common.confirm')}
        cancelLabel={t('common.cancel')}
        onCancel={() => setPendingConfirm(null)}
        onConfirm={() => {
          setPendingConfirm(null);
          if (readOnly || saving || verify || moved) return;
          setRevealed({});
          void submit();
        }}
      />
    </form>
  );
}
