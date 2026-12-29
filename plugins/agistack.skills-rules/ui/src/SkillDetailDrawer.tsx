import { useLocalDraft } from '@agistack/plugin-ui-sdk';
import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Code2, Edit3, FileText, Save, X } from 'lucide-react';
import type { SkillDetailDto } from '@agistack/skills-rules-contracts/generated/SkillDetailDto';
import type { SkillWriteRequest } from '@agistack/skills-rules-contracts/generated/SkillWriteRequest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { createSkillsT, skillSaveError } from './locale';

function stripFrontmatter(raw: string): string {
  const normalized = raw.replace(/\r\n/g, '\n');
  if (!normalized.startsWith('---\n')) return normalized;
  const end = normalized.indexOf('\n---', 4);
  if (end === -1) return normalized;
  return normalized.slice(end + 4).replace(/^\n+/, '');
}

export function SkillDetailDrawer({
  sdk, skillName, readOnly,
  routes,
  Markdown,
  locale,
  onClose,
  onSaved,
}: {
  sdk?: PluginUiSdk;
  readOnly?: boolean;
  skillName: string;
  routes: PluginUiSdk['routes'];
  Markdown?: PluginUiSdk['ui']['Markdown'];
  locale: string;
  onClose: () => void;
  onSaved: (detail: SkillDetailDto) => void;
}) {
  const tr = createSkillsT(locale);
  const drawer = useRef<HTMLElement>(null);
  const [detail, setDetail] = useState<SkillDetailDto | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState(false);
  const [showRaw, setShowRaw] = useState(false);
  const writable = !readOnly && !!detail?.editable && !!detail.file_version;
  const [unverified, setUnverified] = useState(false);
  const local = useLocalDraft(sdk,detail ?
    JSON.stringify(['skill',sdk?.scope.getSnapshot().sessionId,skillName]) : null);
  const [confirm,setConfirm] = useState<'leave'|'discard'>();
  const savedDraft = (() => {
    if (!local.value) return;
    try {
      const value = JSON.parse(local.value);
      if ((Number.isSafeInteger(value?.base) || typeof value?.base === 'string') &&
          typeof value.content === 'string') {
        return {base:value.base as number | string,content:value.content as string};
      }
    } catch { /* Ignore malformed local state. */ }
  })();
  // A numeric base belongs to the old toggle-only revision scheme. Always
  // require a comparison before the user can adopt the current file version.
  const conflict = !!savedDraft && savedDraft.base !== detail?.file_version;
  const draft = savedDraft?.content ?? detail?.content ?? '';
  const setDraft = (content:string) => local.setValue(JSON.stringify({base:savedDraft?.base ?? detail?.file_version,content}));
  const changed = !!savedDraft && draft !== detail?.content;
  const close = () => editing && changed ? setConfirm('leave') : onClose();
  useEffect(()=>{ if (local.edited) setEditing(true); },[local.edited]);
  const [saving, setSaving] = useState(false);

  // The settings frame scrolls independently. The drawer follows the entire
  // grid, so even the last card can open a preview completely below the fold.
  useLayoutEffect(() => {
    const panel = drawer.current;
    if (!panel) return;
    const trigger = document.activeElement;
    panel.focus();
    return () => {
      if (panel.contains(document.activeElement) && trigger instanceof HTMLElement && trigger.isConnected) {
        trigger.focus();
      }
    };
  }, []);

  useLayoutEffect(() => {
    const panel = drawer.current;
    if (!loading && panel && document.activeElement === panel) {
      panel.scrollIntoView?.({ block: 'nearest', behavior: 'instant' });
    }
  }, [loading]);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    setEditing(false);
    setShowRaw(false);
    void routes
      .fetch<SkillDetailDto>(`/skills/${encodeURIComponent(skillName)}`)
      .then((res) => {
        if (!cancelled) {
          setDetail(res);
        }
      })
      .catch((err) => {
        if (!cancelled) setError(tr('loadDetailFailed', { err: String(err) }));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [routes, skillName]);

  useEffect(() => {
    const onKeyDown = (ev: KeyboardEvent) => {
      if (ev.key !== 'Escape' || ev.isComposing || ev.keyCode === 229 || ev.defaultPrevented) return;
      ev.preventDefault();
      if (confirm) setConfirm(undefined);
      else close();
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  });

  const handleSave = async () => {
    if (!detail?.file_version || !writable || saving || conflict || unverified || !changed) return;
    setSaving(true);
    setError(null);
    try {
      const payload: SkillWriteRequest = {
        operation: 'edit',
        name: detail.summary.name,
        markdown: draft,
        expected_file_version: detail.file_version,
      };
      const saved = await routes.fetch<SkillDetailDto>('/skills', {
        method: 'POST',
        body: JSON.stringify(payload),
      });
      if (!saved?.file_version || saved.summary.name !== skillName || saved.content !== draft) {
        throw Error('Unconfirmed skill');
      }
      setDetail(saved);
      if (local.isCurrent(local.revision)) {
        local.clear(local.revision);
        setEditing(false);
      } else {
        local.setValue(value => JSON.stringify({...JSON.parse(value),base:saved.file_version}));
      }
      onSaved(saved);
    } catch (err) {
      const status = (err as { status?: number })?.status;
      if (status === 409) {
        setUnverified(true);
        try {
          const latest = await routes.fetch<SkillDetailDto>(`/skills/${encodeURIComponent(skillName)}`);
          if (!latest.editable || !latest.file_version || latest.summary.name !== skillName) {
            throw Error('Unavailable skill');
          }
          setDetail(latest);
          setUnverified(false);
          if (latest.file_version === detail.file_version) setError(tr('writeUnknown'));
        } catch {
          setError(tr('unavailableSource'));
        }
      } else {
        setError(tr(skillSaveError(status)));
      }
    } finally {
      setSaving(false);
    }
  };

  const baseText = (() => {
    const base = detail?.summary.resource_base;
    if (!base) return null;
    if (base.kind === 'directory') {
      return base.host ? `${base.path} (${base.host})` : base.path;
    }
    if (base.kind === 'url') return base.url;
    return base.description;
  })();

  const renderedBody = detail ? stripFrontmatter(detail.content) : '';

  return (
    <section
      ref={drawer}
      tabIndex={-1}
      className="card"
      role="dialog"
      aria-label={skillName}
      data-testid="skill-detail-drawer"
      style={{ borderColor: 'var(--border-strong)' }}
    >
      <div className="card-title">
        <span className="card-title-left">
          <FileText size={15} />
          <span className="mono">{skillName}</span>
          {detail?.summary.source_scope && (
            <span className="pill neutral">{detail.summary.source_scope}</span>
          )}
          {detail?.summary.version && (
            <span className="pill neutral mono">v{detail.summary.version}</span>
          )}
        </span>
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
          {detail && !editing && Markdown && (
            <button
              type="button"
              className="btn sm"
              data-testid="skill-detail-mode-toggle"
              onClick={() => setShowRaw((v) => !v)}
            >
              <Code2 size={12} />
              {showRaw ? tr('viewMarkdown') : tr('viewRaw')}
            </button>
          )}
          {writable && !editing && (
            <button
              type="button"
              className="btn sm"
              disabled={!local.ready}
              onClick={() => setEditing(true)}
            >
              <Edit3 size={12} />
              {tr('editSkill')}
            </button>
          )}
          <button
            type="button"
            className="btn sm"
            aria-label={tr('closeDrawer')}
            onClick={close}
          >
            <X size={12} />
            {tr('closeDrawer')}
          </button>
        </div>
      </div>

      {loading && <div className="card-subtitle">{tr('loadingDetail')}</div>}
      {error && (
        <div className="pill err" role="alert">
          {error}
        </div>
      )}

      {detail && !loading && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
          <div className="card-subtitle">{detail.summary.description}</div>
          {!writable && <div className="card-subtitle">{tr('readOnly')}</div>}

          <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8, fontSize: 12 }}>
            {detail.summary.invocation && !detail.summary.invocation.model_invocable && (
              <span className="pill warn">{tr('userOnlyBadge')}</span>
            )}
            {detail.summary.invocation && !detail.summary.invocation.user_invocable && (
              <span className="pill neutral">{tr('modelOnlyBadge')}</span>
            )}
            {baseText && (
              <span className="pill neutral mono" title={tr('resourceBaseLabel')}>
                {tr('resourceBaseLabel')}: {baseText}
              </span>
            )}
          </div>

          {detail.summary.allowed_tools.length > 0 && (
            <div style={{ fontSize: 12 }}>
              <span style={{ color: 'var(--text-muted)', marginRight: 6 }}>
                {tr('allowedToolsLabel')}:
              </span>
              <span className="mono">{detail.summary.allowed_tools.join(', ')}</span>
            </div>
          )}

          <div style={{ fontSize: 12 }}>
            <div style={{ color: 'var(--text-muted)', marginBottom: 4 }}>
              {tr('bundledResourcesLabel')} ({detail.summary.resources.length})
            </div>
            {detail.summary.resources.length === 0 ? (
              <span style={{ color: 'var(--text-muted)' }}>{tr('noResources')}</span>
            ) : (
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6 }}>
                {detail.summary.resources.map((r) => (
                  <span key={r} className="pill neutral mono">
                    {r}
                  </span>
                ))}
              </div>
            )}
          </div>

          {editing ? (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
              {conflict && <div role="alert">
                {tr('versionChanged')}
                <pre>{detail.content}</pre>
                {writable && !unverified && <button type="button" className="btn sm" onClick={()=>
                  local.setValue(JSON.stringify({base:detail.file_version,content:draft}))}>
                  {tr('resumeOnVersion')}
                </button>}
              </div>}
              {confirm && <div role="alertdialog" aria-label={tr('closeDrawer')}>
                <p>{tr('discardBody', { name: skillName })}</p>
                <button type="button" className="btn sm" autoFocus onClick={()=>setConfirm(undefined)}>{tr('keepEditing')}</button>
                {confirm === 'leave' && sdk?.drafts && <>
                  {!local.saved && <p role="status">
                    {tr('saveUnconfirmed')}
                  </p>}
                  <button type="button" className="btn sm" disabled={!local.saved} onClick={onClose}>
                    {tr('keepDraftClose')}
                  </button>
                </>}
                <button type="button" className="btn sm" disabled={saving} onClick={()=>{
                  local.clear(local.revision); setConfirm(undefined); setEditing(false);
                  if (confirm==='leave') onClose();
                }}>{tr('discardEdits')}</button>
              </div>}
              <textarea
                aria-label={tr('skillContentLabel')}
                className="mono"
                rows={12}
                value={draft}
                onChange={(e) => setDraft(e.target.value)}
                style={{
                  width: '100%',
                  padding: 10,
                  borderRadius: 6,
                  border: '1px solid var(--border-strong)',
                  background: 'var(--bg-surface)',
                  color: 'var(--text-primary)',
                  fontSize: 12,
                }}
              />
              <div style={{ display: 'flex', gap: 8, justifyContent: 'flex-end' }}>
                <button
                  type="button"
                  className="btn sm"
                  onClick={() => {
                    if (changed) setConfirm('discard');
                    else { local.clear(local.revision); setEditing(false); }
                  }}
                >
                  {tr('cancel')}
                </button>
                <button
                  type="button"
                  className="btn sm primary"
                  disabled={saving || conflict || !local.ready || !writable || unverified || !changed}
                  onClick={() => void handleSave()}
                >
                  <Save size={12} />
                  {saving ? tr('saving') : tr('saveSkill')}
                </button>
              </div>
            </div>
          ) : Markdown && !showRaw ? (
            <div
              data-testid="skill-detail-markdown"
              style={{
                padding: 12,
                borderRadius: 6,
                border: '1px solid var(--border-hairline)',
                background: 'var(--bg-surface)',
                maxHeight: 320,
                overflow: 'auto',
                fontSize: 13,
              }}
            >
              <Markdown text={renderedBody || detail.content} />
            </div>
          ) : (
            <pre
              className="mono"
              data-testid="skill-detail-raw"
              style={{
                margin: 0,
                padding: 10,
                borderRadius: 6,
                border: '1px solid var(--border-hairline)',
                background: 'var(--bg-surface)',
                fontSize: 12,
                maxHeight: 280,
                overflow: 'auto',
                whiteSpace: 'pre-wrap',
              }}
            >
              {detail.content}
            </pre>
          )}
        </div>
      )}
    </section>
  );
}
