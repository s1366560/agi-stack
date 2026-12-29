import type React from 'react';
import { useCallback, useEffect, useState } from 'react';
import { AlertTriangle, CheckCircle2, Monitor, Shield, SlidersHorizontal } from 'lucide-react';
import {
  useI18n,
  usePluginScope,
  type PluginSettingsViewProps,
} from '@agistack/plugin-ui-sdk';
import type { OpenskyDisplayDto } from '@agistack/opensky-contracts/generated/OpenskyDisplayDto';
import type { OpenskySettingsDto } from '@agistack/opensky-contracts/generated/OpenskySettingsDto';

import { translateOpensky, type OpenskyI18nKey } from './locale';
import { fetchDisplays, formatOpenskyError, selectDisplay } from './openskyApi';

export type OpenskyReviewMode = 'matters' | 'every' | 'never';
export type OpenskyRiskSensitivity = 'standard' | 'strict' | 'relaxed';

type OpenskySettingsForm = OpenskySettingsDto & {
  review_mode: OpenskyReviewMode;
  sensitivity: OpenskyRiskSensitivity;
  share_controls: boolean;
};

const DEFAULT_FORM: OpenskySettingsForm = {
  locale: 'auto',
  hotkey: 'CommandOrControl+Shift+Space',
  window_only: false,
  voice_enabled: false,
  selected_display_id: null,
  show_overlay_marks: true,
  max_recording_seconds: 15,
  require_hand_for_risky: true,
  review_mode: 'matters',
  sensitivity: 'standard',
  share_controls: false,
};

function parseReviewMode(raw: unknown): OpenskyReviewMode {
  if (raw === 'every' || raw === 'never' || raw === 'matters') return raw;
  return 'matters';
}

function parseSensitivity(raw: unknown): OpenskyRiskSensitivity {
  if (raw === 'strict' || raw === 'high') return 'strict';
  if (raw === 'relaxed' || raw === 'low') return 'relaxed';
  if (raw === 'standard' || raw === 'normal') return 'standard';
  return 'standard';
}

function hydrateSettings(raw: Record<string, unknown> | null | undefined): OpenskySettingsForm {
  if (!raw) return { ...DEFAULT_FORM };
  const maxRec = typeof raw.max_recording_seconds === 'number'
    ? Math.min(15, Math.max(1, Math.round(raw.max_recording_seconds)))
    : DEFAULT_FORM.max_recording_seconds;
  return {
    locale: typeof raw.locale === 'string' && raw.locale.trim() ? raw.locale : DEFAULT_FORM.locale,
    hotkey: typeof raw.hotkey === 'string' && raw.hotkey.trim() ? raw.hotkey : DEFAULT_FORM.hotkey,
    window_only: typeof raw.window_only === 'boolean' ? raw.window_only : DEFAULT_FORM.window_only,
    voice_enabled:
      typeof raw.voice_enabled === 'boolean' ? raw.voice_enabled : DEFAULT_FORM.voice_enabled,
    selected_display_id:
      typeof raw.selected_display_id === 'string' && raw.selected_display_id.trim()
        ? raw.selected_display_id
        : null,
    show_overlay_marks:
      typeof raw.show_overlay_marks === 'boolean'
        ? raw.show_overlay_marks
        : DEFAULT_FORM.show_overlay_marks,
    max_recording_seconds: maxRec,
    require_hand_for_risky:
      typeof raw.require_hand_for_risky === 'boolean'
        ? raw.require_hand_for_risky
        : DEFAULT_FORM.require_hand_for_risky,
    review_mode: parseReviewMode(raw.review_mode ?? raw.reviewMode),
    sensitivity: parseSensitivity(raw.sensitivity),
    share_controls:
      typeof raw.share_controls === 'boolean'
        ? raw.share_controls
        : typeof raw.shareControls === 'boolean'
          ? raw.shareControls
          : DEFAULT_FORM.share_controls,
  };
}

export function OpenskySettingsPanel({
  sdk,
  section,
  onSave,
  onRefreshAssembly,
  canManageConfig = true,
  reportIssue,
  registerCloseGuard,
}: PluginSettingsViewProps): React.JSX.Element {
  const { locale: scopeLocale } = usePluginScope(sdk);
  const { t, locale: i18nLocale } = useI18n();
  const activeLocale = scopeLocale || i18nLocale || 'en';
  const tr = useCallback(
    (key: OpenskyI18nKey, params?: Record<string, string | number>) =>
      translateOpensky(key, activeLocale, t, params),
    [activeLocale, t],
  );

  const initialRecord =
    section?.value && typeof section.value === 'object' ? section.value : null;
  const initialKey = initialRecord ? JSON.stringify(initialRecord) : '';

  const [form, setForm] = useState<OpenskySettingsForm>(() => hydrateSettings(initialRecord));
  const [displays, setDisplays] = useState<OpenskyDisplayDto[]>([]);
  const [saving, setSaving] = useState(false);
  const [unconfirmed, setUnconfirmed] = useState(false);
  const [loadedDisplays, setLoadedDisplays] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => registerCloseGuard?.(() => !saving), [registerCloseGuard, saving]);

  useEffect(() => {
    if (initialKey) {
      try {
        setForm(hydrateSettings(JSON.parse(initialKey) as Record<string, unknown>));
      } catch {
        // Keep current draft if serialized snapshot could not be parsed.
      }
      return;
    }
    let active = true;
    void sdk.settings
      .get()
      .then((loaded) => {
        if (active) setForm(hydrateSettings(loaded));
      })
      .catch(() => {
        if (active) reportIssue?.('read', true);
      });
    return () => {
      active = false;
    };
  }, [initialKey, reportIssue, sdk]);

  useEffect(() => {
    let active = true;
    void fetchDisplays(sdk)
      .then((items) => {
        if (active) setDisplays(items);
      })
      .catch(() => { if (active) setDisplays([]); })
      .finally(() => { if (active) setLoadedDisplays(true); });
    return () => {
      active = false;
    };
  }, [sdk]);

  const handleSensitivityChange = (next: OpenskyRiskSensitivity): void => {
    setForm((prev) => ({
      ...prev,
      sensitivity: next,
      require_hand_for_risky: next === 'strict' ? true : prev.require_hand_for_risky,
    }));
  };

  const applyDisplay = async (): Promise<boolean> => {
    const { displays: current, confirmed } = await selectDisplay(sdk, form.selected_display_id);
    setDisplays(current);
    setLoadedDisplays(true);
    setUnconfirmed(!confirmed);
    reportIssue?.('write', !confirmed);
    if (!confirmed) setError(tr('opensky.settings.displayUnconfirmed'));
    return confirmed;
  };

  const retryDisplay = async () => {
    if (!canManageConfig || saving) return;
    setSaving(true);
    setError(null);
    try {
      if (await applyDisplay()) setNotice(tr('opensky.settings.displayApplied'));
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setSaving(false);
    }
  };

  const handleSave = async (e: React.FormEvent<HTMLFormElement>): Promise<void> => {
    e.preventDefault();
    if (!canManageConfig || saving) return;
    setSaving(true);
    setNotice(null);
    setError(null);

    const payload: Record<string, unknown> = {
      ...(initialRecord ?? {}),
      locale: form.locale,
      hotkey: form.hotkey,
      window_only: form.window_only,
      voice_enabled: form.voice_enabled,
      selected_display_id: form.selected_display_id,
      show_overlay_marks: form.show_overlay_marks,
      max_recording_seconds: Math.min(15, Math.max(1, form.max_recording_seconds)),
      require_hand_for_risky: form.require_hand_for_risky,
      review_mode: form.review_mode,
      sensitivity: form.sensitivity,
      share_controls: form.share_controls,
    };

    try {
      if (onSave) {
        await onSave(sdk.pluginId, payload);
      } else {
        await sdk.settings.update(payload);
      }
      const shouldApply = displays.length > 0 || form.selected_display_id !== null ||
        initialRecord?.selected_display_id != null || unconfirmed;
      if (shouldApply && !(await applyDisplay())) return;
      reportIssue?.('write', false);
      setNotice(tr('opensky.settings.saved'));
      await onRefreshAssembly?.();
    } catch (err) {
      reportIssue?.('write', true);
      setError(formatOpenskyError(err, tr));
    } finally {
      setSaving(false);
    }
  };

  return (
    <form
      className="opensky-page"
      data-testid="opensky-settings-panel"
      onSubmit={(e) => void handleSave(e)}
    >
      <header className="opensky-header">
        <div className="opensky-title-group">
          <SlidersHorizontal size={18} />
          <div>
            <h2>{tr('opensky.settings.title')}</h2>
            <p className="opensky-muted">{tr('opensky.settings.subtitle')}</p>
          </div>
        </div>
        <button
          type="submit"
          className="btn primary sm"
          data-testid="opensky-settings-save-btn"
          disabled={!canManageConfig || saving}
        >
          {saving ? tr('opensky.settings.saving') : tr('opensky.settings.save')}
        </button>
      </header>

      {notice && (
        <div className="opensky-notice" role="status" data-testid="opensky-settings-notice">
          <CheckCircle2 size={14} />
          <span>{notice}</span>
        </div>
      )}
      {error && (
        <div className="opensky-error" role="alert" data-testid="opensky-settings-error">
          <AlertTriangle size={14} />
          <span>{error}</span>
          {unconfirmed && canManageConfig && (
            <button type="button" className="btn sm" disabled={saving} onClick={() => void retryDisplay()}>
              {tr('opensky.settings.retryDisplay')}
            </button>
          )}
        </div>
      )}

      <section className="opensky-card">
        <div className="opensky-card-header">
          <div className="opensky-inline-title">
            <Shield size={15} />
            <h3>{tr('opensky.settings.reviewMode')}</h3>
          </div>
        </div>

        <div className="opensky-field-grid">
          <label className="form-row">
            <span className="form-label">{tr('opensky.settings.reviewMode')}</span>
            <select
              className="select-input"
              data-testid="opensky-setting-review-mode"
              disabled={!canManageConfig || saving}
              value={form.review_mode}
              onChange={(e) =>
                setForm((prev) => ({ ...prev, review_mode: parseReviewMode(e.target.value) }))
              }
            >
              <option value="matters">{tr('opensky.settings.reviewMatters')}</option>
              <option value="every">{tr('opensky.settings.reviewEvery')}</option>
              <option value="never">{tr('opensky.settings.reviewNever')}</option>
            </select>
            <span className="opensky-muted">{tr('opensky.settings.reviewHint')}</span>
          </label>

          <label className="form-row">
            <span className="form-label">{tr('opensky.settings.sensitivity')}</span>
            <select
              className="select-input"
              data-testid="opensky-setting-sensitivity"
              disabled={!canManageConfig || saving}
              value={form.sensitivity}
              onChange={(e) => handleSensitivityChange(parseSensitivity(e.target.value))}
            >
              <option value="standard">{tr('opensky.settings.sensitivityStandard')}</option>
              <option value="strict">{tr('opensky.settings.sensitivityStrict')}</option>
              <option value="relaxed">{tr('opensky.settings.sensitivityRelaxed')}</option>
            </select>
          </label>

          <label className="opensky-toggle-row">
            <span>{tr('opensky.settings.requireHand')}</span>
            <input
              type="checkbox"
              data-testid="opensky-setting-require-hand"
              disabled={!canManageConfig || saving}
              checked={form.require_hand_for_risky}
              onChange={(e) =>
                setForm((prev) => ({ ...prev, require_hand_for_risky: e.target.checked }))
              }
            />
          </label>

          <label className="opensky-toggle-row">
            <div>
              <div>{tr('opensky.settings.shareControls')}</div>
              <div className="opensky-muted">{tr('opensky.settings.shareControlsHint')}</div>
            </div>
            <input
              type="checkbox"
              data-testid="opensky-setting-share-controls"
              disabled={!canManageConfig || saving}
              checked={form.share_controls}
              onChange={(e) =>
                setForm((prev) => ({ ...prev, share_controls: e.target.checked }))
              }
            />
          </label>
        </div>
      </section>

      <section className="opensky-card">
        <div className="opensky-card-header">
          <div className="opensky-inline-title">
            <Monitor size={15} />
            <h3>{tr('opensky.settings.display')}</h3>
          </div>
        </div>

        <div className="opensky-field-grid">
          <label className="form-row">
            <span className="form-label">{tr('opensky.settings.display')}</span>
            <select
              className="select-input"
              data-testid="opensky-setting-display"
              disabled={!canManageConfig || saving}
              value={form.selected_display_id ?? ''}
              onChange={(e) => {
                const next = e.target.value || null;
                setForm((prev) => ({ ...prev, selected_display_id: next }));
                setUnconfirmed(false);
                setNotice(null);
                setError(null);
              }}
            >
              <option value="">{tr('opensky.settings.displayAuto')}</option>
              {form.selected_display_id && !displays.some((d) => d.id === form.selected_display_id) && (
                <option value={form.selected_display_id} disabled>
                  {tr('opensky.settings.displayUnavailable', { id: form.selected_display_id })}
                </option>
              )}
              {displays.map((disp) => (
                <option key={disp.id} value={disp.id}>
                  {disp.name} ({disp.width}x{disp.height})
                </option>
              ))}
            </select>
            {loadedDisplays && (
              <span className="opensky-muted">
                {tr('opensky.settings.currentDisplay', {
                  name: displays.find((d) => d.is_selected)?.name ?? tr('opensky.settings.displayUnknown'),
                })}
              </span>
            )}
          </label>

          <label className="form-row">
            <span className="form-label">{tr('opensky.settings.locale')}</span>
            <select
              className="select-input"
              data-testid="opensky-setting-locale"
              disabled={!canManageConfig || saving}
              value={form.locale}
              onChange={(e) => setForm((prev) => ({ ...prev, locale: e.target.value }))}
            >
              <option value="auto">Auto</option>
              <option value="en">English</option>
              <option value="zh-CN">Chinese (Simplified)</option>
              <option value="zh-TW">Chinese (Traditional)</option>
              <option value="ko">Korean</option>
            </select>
          </label>

          <label className="form-row">
            <span className="form-label">{tr('opensky.settings.hotkey')}</span>
            <input
              type="text"
              className="text-input mono"
              data-testid="opensky-setting-hotkey"
              disabled={!canManageConfig || saving}
              value={form.hotkey}
              onChange={(e) => setForm((prev) => ({ ...prev, hotkey: e.target.value }))}
            />
          </label>

          <label className="form-row">
            <span className="form-label">{tr('opensky.settings.maxRecording')}</span>
            <input
              type="number"
              min={1}
              max={15}
              className="text-input mono"
              data-testid="opensky-setting-max-recording"
              disabled={!canManageConfig || saving}
              value={form.max_recording_seconds}
              onChange={(e) =>
                setForm((prev) => ({
                  ...prev,
                  max_recording_seconds: Math.min(15, Math.max(1, Number(e.target.value) || 1)),
                }))
              }
            />
          </label>

          <label className="opensky-toggle-row">
            <span>{tr('opensky.settings.windowOnly')}</span>
            <input
              type="checkbox"
              data-testid="opensky-setting-window-only"
              disabled={!canManageConfig || saving}
              checked={form.window_only}
              onChange={(e) => setForm((prev) => ({ ...prev, window_only: e.target.checked }))}
            />
          </label>

          <label className="opensky-toggle-row">
            <span>{tr('opensky.settings.voiceEnabled')}</span>
            <input
              type="checkbox"
              data-testid="opensky-setting-voice-enabled"
              disabled={!canManageConfig || saving}
              checked={form.voice_enabled}
              onChange={(e) => setForm((prev) => ({ ...prev, voice_enabled: e.target.checked }))}
            />
          </label>

          <label className="opensky-toggle-row">
            <span>{tr('opensky.settings.showOverlays')}</span>
            <input
              type="checkbox"
              data-testid="opensky-setting-show-overlays"
              disabled={!canManageConfig || saving}
              checked={form.show_overlay_marks}
              onChange={(e) =>
                setForm((prev) => ({ ...prev, show_overlay_marks: e.target.checked }))
              }
            />
          </label>
        </div>
      </section>
    </form>
  );
}
