import { useLocalDraft } from '@agistack/plugin-ui-sdk';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { AlertTriangle, BookOpen, Eye, FileCode2, Plus, RefreshCw, Search } from 'lucide-react';
import type { PluginSettingsViewProps } from '@agistack/plugin-ui-sdk';
import type { ProjectRuleDto } from '@agistack/skills-rules-contracts/generated/ProjectRuleDto';
import type { SkillDetailDto } from '@agistack/skills-rules-contracts/generated/SkillDetailDto';
import type { SkillSummaryDto } from '@agistack/skills-rules-contracts/generated/SkillSummaryDto';
import type { ToggleSkillRequest } from '@agistack/skills-rules-contracts/generated/ToggleSkillRequest';
import type { SkillWriteRequest } from '@agistack/skills-rules-contracts/generated/SkillWriteRequest';
import { SkillsProvider, useSkillWorkspace } from './SkillsProvider';
import { SkillSummary } from './SkillSummary';
import { SkillDetailDrawer } from './SkillDetailDrawer';
import { createSkillsT, skillSaveError } from './locale';

type FilterKind = 'all' | 'workspace' | 'user' | 'user_only';

interface ScanDiagnostics {
  can_manage?: boolean;
  workspace_token?: string;
  read_errors?: number;
  oversized?: number;
  truncated?: number;
  invalid_frontmatter?: number;
}

function parseScanHeader(headers?: Headers): ScanDiagnostics | null {
  const raw = headers?.get('x-agistack-skills-scan');
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as ScanDiagnostics;
    return parsed && typeof parsed === 'object' ? parsed : null;
  } catch {
    return null;
  }
}

function readDraft(raw: string) {
  if (!raw) return;
  try {
    const value = JSON.parse(raw);
    if (typeof value?.name === 'string' && typeof value.content === 'string') {
      return { name: value.name as string, content: value.content as string };
    }
  } catch { /* Ignore malformed local data. */ }
}

function skillTemplate(name: string): string {
  const safe = name.trim() || 'my-skill';
  return [
    '---',
    `name: ${safe}`,
    'description: Concise description of when to use this skill',
    '---',
    '',
    `# ${safe}`,
    '',
    'Step-by-step instructions for this skill.',
  ].join('\n');
}

type PanelProps = {
  open?: () => void;
  rescan?: () => Promise<void>;
  countWorkflows?: () => Promise<number>;
};

export function SkillsPanel(props: PanelProps) {
  const workspace = useSkillWorkspace();
  if (!workspace) return null;
  if (props.open) return <SkillSummary workspace={workspace} open={props.open}/>;
  const scope = workspace.owner.sdk.scope.getSnapshot();
  return <Panel key={JSON.stringify([scope.workspaceGeneration,scope.capabilityGeneration])} {...props} workspace={workspace} />;
}

const noopRuntime = {
  notify: () => {},
  navigate: () => {},
  setConnectionStatus: () => {},
  setRuntimeError: () => {},
  setActiveScopeKey: () => {},
};

export function SkillsSettingsView({ sdk }: Partial<PluginSettingsViewProps> & Pick<PluginSettingsViewProps, 'sdk'>) {
  const existing = useSkillWorkspace();
  const reload = useCallback(async () => {
    await sdk.routes.fetch('/reload', { method: 'POST', body: '{}' });
  }, [sdk.routes]);
  const panel = <SkillsPanel rescan={reload} />;
  if (existing) {
    return <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>{panel}</div>;
  }
  return (
    <SkillsProvider sdk={sdk} hostRuntime={noopRuntime}>
      <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>{panel}</div>
    </SkillsProvider>
  );
}

function Panel({
  rescan,
  countWorkflows,
  workspace,
}: PanelProps & {
  workspace: NonNullable<ReturnType<typeof useSkillWorkspace>>;
}) {
  const { owner, issue, skillsRevision, report, text, locale } = workspace;
  const routes = owner.sdk.routes;
  const tr = useMemo(() => createSkillsT(locale), [locale]);
  const [skills, setSkills] = useState<SkillSummaryDto[]>([]);
  const [rules, setRules] = useState<ProjectRuleDto[]>([]);
  const [scan, setScan] = useState<ScanDiagnostics | null>(null);
  const scanDiagnostics = scan && (scan.oversized || scan.invalid_frontmatter || scan.read_errors || scan.truncated)
    ? scan : null;
  const canManage = scan?.can_manage !== false;
  const workspaceToken = canManage && typeof scan?.workspace_token === 'string' ? scan.workspace_token : undefined;
  const [workspaceChanged, setWorkspaceChanged] = useState(false);
  const [status, setStatus] = useState<string>();
  const [busy, setBusy] = useState<'read' | 'rescan' | 'toggle' | null>('read');
  const [ready, setReady] = useState<typeof owner>();
  const [query, setQuery] = useState('');
  const [filter, setFilter] = useState<FilterKind>('all');
  const [selectedSkill, setSelectedSkill] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);
  const [discarding, setDiscarding] = useState<string>();
  const session = owner.sdk.scope.getSnapshot().sessionId;
  const form = useLocalDraft(owner.sdk, workspaceToken ? JSON.stringify(['skill-create', session, workspaceToken]) : null);
  // Older drafts had no workspace. Never attach one silently, and keep the
  // old copy until the user-selected destination confirms local storage.
  const legacy = useLocalDraft(owner.sdk, creating ? JSON.stringify(['skill-create', session]) : null);
  const [recovery, setRecovery] = useState<string>();
  useEffect(() => {
    if (recovery && recovery === legacy.revision && form.saved) {
      legacy.clear(recovery);
      setRecovery(undefined);
    }
  }, [form.saved, recovery, legacy.revision, legacy.clear]);
  const { name: newName, content: newContent } = useMemo(() =>
    readDraft(form.value) ?? { name: '', content: skillTemplate('my-skill') }, [form.value]);
  const updateNew = (name:string,content:string) => form.setValue(JSON.stringify({name,content}));
  const [createBusy, setCreateBusy] = useState(false);
  const [createError, setCreateError] = useState<string>();
  const duplicate = skills.some(skill => skill.name === newName.trim());

  const load = useCallback(async () => {
    const reading = (owner.reading = Symbol());
    const current = () => owner.active && owner.reading === reading;
    setBusy('read');
    setStatus(undefined);
    try {
      if (owner.writing) await owner.writing;
      if (!current()) return;
      const skillsPromise = routes.fetchWithHeaders
        ? routes.fetchWithHeaders<SkillSummaryDto[]>('/skills')
        : routes.fetch<SkillSummaryDto[]>('/skills').then((data) => ({ data, headers: new Headers() }));
      const [skRes, rl] = await Promise.all([
        skillsPromise,
        routes.fetch<ProjectRuleDto[]>('/rules'),
      ]);
      if (!current()) return;
      const sk = skRes.data;
      setSkills(sk);
      setScan(parseScanHeader(skRes.headers));
      setWorkspaceChanged(false);
      setRules(rl);
      setReady(owner);
      report();
      return { sk, rl };
    } catch {
      if (current()) report('read');
    } finally {
      if (current()) setBusy(null);
    }
  }, [routes, report, owner]);

  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    void load();
    return () => {
      mounted.current = false;
    };
  }, [load]);

  const lastRevision = useRef(skillsRevision);
  useEffect(() => {
    if (skillsRevision === lastRevision.current) return;
    lastRevision.current = skillsRevision;
    if (!busy && !issue && !creating && !selectedSkill) {
      void load();
    }
  }, [skillsRevision, busy, issue, creating, selectedSkill, load]);

  const blocked = !!busy || !!issue || !canManage;
  function write(kind: 'rescan' | 'toggle', run: () => Promise<void>) {
    if (blocked || !owner.active || owner.writing || owner.raised) return;
    owner.reading = undefined;
    setBusy(kind);
    setStatus(undefined);
    owner.writing = run()
      .then(
        () => true,
        () => {
          report(kind);
          return false;
        },
      )
      .finally(() => {
        owner.writing = undefined;
        if (owner.active) setBusy(null);
      });
    return owner.writing;
  }

  const handleRescanWorkspace = async () => {
    if (!rescan) return;
    const scanned = await write('rescan', rescan);
    if (!scanned || !mounted.current || !owner.active) return;
    const [data, workflows] = await Promise.all([
      load(),
      countWorkflows ? countWorkflows().catch(() => null) : Promise.resolve(null),
    ]);
    if (!data || !owner.active) return;
    const { sk, rl } = data;
    setStatus(workflows == null
      ? tr('rescanWithoutWorkflows', { skills: sk.length, rules: rl.length })
      : tr('rescanDone', { skills: sk.length, workflows, rules: rl.length }));
  };

  const handleToggleSkill = (name: string, enabled: boolean) => {
    write('toggle', async () => {
      const updated = await routes.fetch<SkillSummaryDto>(
        `/skills/${encodeURIComponent(name)}`,
        { method: 'PUT', body: JSON.stringify({ enabled } satisfies ToggleSkillRequest) },
      );
      if (!owner.active) return;
      setSkills((prev) =>
        prev.map((s) =>
          s.name === name
            ? {
                ...s,
                ...updated,
                resources: Array.isArray(updated.resources) ? updated.resources : s.resources,
              }
            : s,
        ),
      );
      setStatus(tr(updated.enabled ? 'skills.toggledEnabled' : 'skills.toggledDisabled', { name }));
    });
  };

  const handleCreateSkill = async () => {
    if (blocked || createBusy || duplicate || !owner.active || !workspaceToken || workspaceChanged) return;
    const trimmed = newName.trim();
    if (!trimmed) return;
    setCreateError(undefined);
    setCreateBusy(true);
    try {
      const payload: SkillWriteRequest = {
        operation: 'create',
        workspace_token: workspaceToken,
        name: trimmed,
        markdown: newContent,
      };
      const created = await routes.fetch<SkillDetailDto>('/skills', {
        method: 'POST',
        body: JSON.stringify(payload),
      });
      if (!owner.active) return;
      if (!created?.file_version || created.summary.name !== trimmed || created.content !== newContent) {
        throw Error('Unconfirmed skill');
      }
      const unchanged = form.isCurrent(form.revision);
      if (unchanged) {
        form.clear(form.revision);
        setCreating(false);
        setSelectedSkill(created.summary.name);
      }
      await load();
      setStatus(tr('saveDone', { name: created.summary.name }));
    } catch (err) {
      if (!owner.active || !form.isCurrent(form.revision)) return;
      const status = (err as { status?: number })?.status;
      if (status === 409) {
        // Read back only the destination. A refresh of the entire panel could
        // replace the open draft with an empty form for a different workspace.
        const latest = await routes.fetchWithHeaders?.('/skills').catch(() => null);
        if (!owner.active) return;
        if (parseScanHeader(latest?.headers)?.workspace_token !== workspaceToken) {
          setWorkspaceChanged(true);
        } else if (form.isCurrent(form.revision)) {
          setCreateError(tr('duplicateName'));
        }
      } else {
        setCreateError(tr(skillSaveError(status)));
      }
    } finally {
      if (owner.active) setCreateBusy(false);
    }
  };

  const visibleSkills = useMemo(() => {
    const q = query.trim().toLowerCase();
    return skills.filter((sk) => {
      if (
        filter === 'workspace' &&
        !sk.source_scope.startsWith('workspace') &&
        sk.source_scope !== 'project'
      ) {
        return false;
      }
      if (filter === 'user' && !sk.source_scope.startsWith('user')) {
        return false;
      }
      if (filter === 'user_only' && sk.invocation?.model_invocable !== false) {
        return false;
      }
      if (!q) return true;
      return (
        sk.name.toLowerCase().includes(q) ||
        (sk.description ?? '').toLowerCase().includes(q) ||
        sk.source_scope.toLowerCase().includes(q)
      );
    });
  }, [filter, query, skills]);

  const warning = issue && (
    <div className="card" role="alert">
      <span>{text[issue]}</span>{' '}
      <button className="btn sm" type="button" disabled={!!busy} onClick={() => void load()}>
        <RefreshCw size={12} />
        {text.refresh}
      </button>
    </div>
  );
  if (ready !== owner) return warning ?? null;

  return (
    <>
      {warning}
      {status && (
        <div>
          <span className="pill neutral" role="status">
            {status}
          </span>
        </div>
      )}

      <section className="card">
        <div className="card-title">
          <span className="card-title-left">
            <FileCode2 size={15} />
            {tr('rulesTitle')}
          </span>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            <span className="pill">{tr('activeCount', { count: rules.length })}</span>
            {canManage && <button
              type="button"
              className="btn sm"
              disabled={blocked || !rescan}
              onClick={() => void handleRescanWorkspace()}
              title={tr('rescanTooltip')}
            >
              <RefreshCw size={12} />
              {busy === 'rescan' ? tr('scanning') : tr('rescanWorkspace')}
            </button>}
          </div>
        </div>
        {rules.length === 0 ? (
          <div className="empty-state">{tr('rulesEmpty')}</div>
        ) : (
          <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
            {rules.map((r) => (
              <span key={r.path} className="pill ok" title={r.path}>
                {tr('ruleSize', { name: r.name, bytes: r.byte_len })}
              </span>
            ))}
          </div>
        )}
      </section>

      <section className="card">
        <div className="card-title">
          <span className="card-title-left">
            <BookOpen size={15} />
            {tr('skillsTitle')}
          </span>
          <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
            <span className="count-badge">
              {tr('enabledSummary', {
                enabled: skills.filter((skill) => skill.enabled).length,
                total: skills.length,
              })}
            </span>
            {workspaceToken && <button
              type="button"
              className="btn sm"
              disabled={blocked || !form.ready}
              onClick={() => {
                setDiscarding(undefined);
                setCreateError(undefined);
                setCreating((v) => !v);
                setSelectedSkill(null);
              }}
            >
              <Plus size={12} />
              {!creating && form.edited ? tr('resumeNew') : tr('newSkill')}
            </button>}
          </div>
        </div>

        {scanDiagnostics && (
          <div
            className="sub-card"
            role="status"
            data-testid="skills-scan-diagnostics"
            style={{
              display: 'flex',
              alignItems: 'center',
              flexWrap: 'wrap',
              gap: 8,
              marginBottom: 12,
              borderColor: 'var(--warning-border)',
            }}
          >
            <AlertTriangle size={14} style={{ color: 'var(--warning-text)' }} />
            <strong style={{ fontSize: 12 }}>{tr('scanIssuesTitle')}:</strong>
            {(scanDiagnostics.invalid_frontmatter ?? 0) > 0 && (
              <span className="pill warn">
                {tr('scanInvalidFrontmatter', { count: scanDiagnostics.invalid_frontmatter ?? 0 })}
              </span>
            )}
            {(scanDiagnostics.oversized ?? 0) > 0 && (
              <span className="pill warn">
                {tr('scanOversized', { count: scanDiagnostics.oversized ?? 0 })}
              </span>
            )}
            {(scanDiagnostics.read_errors ?? 0) > 0 && (
              <span className="pill err">
                {tr('scanReadErrors', { count: scanDiagnostics.read_errors ?? 0 })}
              </span>
            )}
            {(scanDiagnostics.truncated ?? 0) > 0 && (
              <span className="pill neutral">
                {tr('scanTruncated', { count: scanDiagnostics.truncated ?? 0 })}
              </span>
            )}
          </div>
        )}

        {creating && (
          <div
            className="sub-card"
            data-testid="skill-create-form"
            style={{ display: 'flex', flexDirection: 'column', gap: 8, marginBottom: 12 }}
          >
            <strong>{tr('createSkillTitle')}</strong>
            {!form.edited && readDraft(legacy.value) && <div>
              <p>{tr('unboundDraft')}</p>
              <button type="button" className="btn sm" onClick={() => {
                setRecovery(legacy.revision);
                form.setValue(legacy.value);
              }}>{tr('reviewDraft')}</button>
            </div>}
            <input
              type="text"
              aria-label={tr('createSkillTitle')}
              placeholder={tr('skillNamePlaceholder')}
              value={newName}
              aria-invalid={duplicate}
              onChange={(e) => {
                setCreateError(undefined);
                const next = e.target.value;
                const previous = newName.trim() || 'my-skill';
                const name = next.trim() || 'my-skill';
                const prefix = '---\nname: ' + previous + '\n';
                const content = newContent === skillTemplate(previous) ? skillTemplate(name)
                  : newContent.startsWith(prefix) ? '---\nname: ' + name + '\n' + newContent.slice(prefix.length) : newContent;
                updateNew(next,content);
              }}
              style={{
                padding: '6px 10px',
                borderRadius: 6,
                border: '1px solid var(--border-strong)',
                background: 'var(--bg-surface)',
                color: 'var(--text-primary)',
                fontSize: 13,
              }}
            />
            {(workspaceChanged || duplicate || createError) && (
              <div role="alert">
                {workspaceChanged ? tr('workspaceChanged') : duplicate ? tr('duplicateName') : createError}
              </div>
            )}
            <textarea
              aria-label={tr('skillContentLabel')}
              className="mono"
              rows={8}
              value={newContent}
              onChange={(e) => updateNew(newName,e.target.value)}
              style={{
                padding: 8,
                borderRadius: 6,
                border: '1px solid var(--border-strong)',
                background: 'var(--bg-surface)',
                color: 'var(--text-primary)',
                fontSize: 12,
              }}
            />
            <div style={{ display: 'flex', gap: 8, justifyContent: 'flex-end' }}>
              {form.edited && !createBusy && (discarding === form.revision ? (
                <div role="alertdialog" aria-label={tr('discardNewDraft')}>
                  <span>{tr('discardNewWarning')}</span>
                  <button type="button" className="btn sm" autoFocus onClick={() => setDiscarding(undefined)}>
                    {tr('keepEditing')}
                  </button>
                  <button type="button" className="btn sm" onClick={() => {
                    form.clear(form.revision);
                    setDiscarding(undefined);
                    setCreating(false);
                  }}>{tr('confirmDiscard')}</button>
                </div>
              ) : (
                <button type="button" className="btn sm" onClick={() => setDiscarding(form.revision)}>
                  {tr('discardDraft')}
                </button>
              ))}
              <button type="button" className="btn sm" onClick={() => setCreating(false)}>
                {tr('cancel')}
              </button>
              <button
                type="button"
                className="btn sm primary"
                disabled={blocked || createBusy || duplicate || !workspaceToken || workspaceChanged || !newName.trim()}
                onClick={() => void handleCreateSkill()}
              >
                {createBusy ? tr('saving') : tr('saveSkill')}
              </button>
            </div>
          </div>
        )}

        {skills.length > 0 && (
          <div
            style={{
              display: 'flex',
              flexWrap: 'wrap',
              alignItems: 'center',
              gap: 8,
              marginBottom: 12,
            }}
          >
            <div
              style={{
                display: 'inline-flex',
                alignItems: 'center',
                gap: 6,
                flex: '1 1 200px',
                padding: '4px 8px',
                borderRadius: 6,
                border: '1px solid var(--border-hairline)',
                background: 'var(--bg-surface)',
              }}
            >
              <Search size={13} style={{ color: 'var(--text-muted)' }} />
              <input
                type="search"
                aria-label={tr('searchPlaceholder')}
                placeholder={tr('searchPlaceholder')}
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                style={{
                  border: 'none',
                  outline: 'none',
                  background: 'transparent',
                  color: 'var(--text-primary)',
                  fontSize: 12,
                  width: '100%',
                }}
              />
            </div>
            {(
              [
                ['all', tr('filterAll')],
                ['workspace', tr('filterWorkspace')],
                ['user', tr('filterUser')],
                ['user_only', tr('filterUserOnly')],
              ] as const
            ).map(([key, label]) => (
              <button
                key={key}
                type="button"
                className={`btn sm ${filter === key ? 'primary' : ''}`.trim()}
                onClick={() => setFilter(key)}
              >
                {label}
              </button>
            ))}
          </div>
        )}

        {skills.length === 0 ? (
          <div className="empty-state">{tr('skillsEmpty')}</div>
        ) : visibleSkills.length === 0 ? (
          <div className="empty-state">{tr('noSearchMatches')}</div>
        ) : (
          <div className="panel-grid-2">
            {visibleSkills.map((sk) => {
              const resourceCount = Array.isArray(sk.resources) ? sk.resources.length : 0;
              const userOnly = sk.invocation?.model_invocable === false;
              const modelOnly = sk.invocation?.user_invocable === false;
              return (
                <article key={sk.name} className="sub-card">
                  <div
                    style={{
                      display: 'flex',
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      gap: 8,
                    }}
                  >
                    <div
                      style={{
                        display: 'inline-flex',
                        alignItems: 'center',
                        gap: 6,
                        flexWrap: 'wrap',
                      }}
                    >
                      <strong>{sk.name}</strong>
                      <span
                        className={
                          sk.source_scope.startsWith('user') ? 'pill neutral' : 'pill violet'
                        }
                      >
                        {sk.source_scope}
                      </span>
                      {userOnly && <span className="pill warn">{tr('userOnlyBadge')}</span>}
                      {modelOnly && <span className="pill neutral">{tr('modelOnlyBadge')}</span>}
                    </div>
                    {canManage ? <label className="toggle-switch toggle-switch-labeled">
                      <input
                        type="checkbox"
                        aria-label={tr('enableSkillAria', { name: sk.name })}
                        checked={sk.enabled}
                        disabled={blocked}
                        onChange={(e) => void handleToggleSkill(sk.name, e.target.checked)}
                      />
                      <span className="toggle-track" aria-hidden="true">
                        <span className="toggle-thumb" />
                      </span>
                      <span>{sk.enabled ? tr('enabled') : tr('disabled')}</span>
                    </label> : <span>{sk.enabled ? tr('enabled') : tr('disabled')}</span>}
                  </div>
                  <div className="card-subtitle">{sk.description}</div>
                  <div
                    className="mono"
                    style={{
                      fontSize: 11,
                      color: 'var(--text-muted)',
                      display: 'flex',
                      justifyContent: 'space-between',
                      alignItems: 'center',
                      paddingTop: 6,
                      borderTop: '1px solid var(--border-hairline)',
                    }}
                  >
                    <span>{tr('resourcesCount', { count: resourceCount })}</span>
                    <button
                      type="button"
                      className="btn sm"
                      aria-haspopup="dialog"
                      onClick={() => setSelectedSkill(sk.name)}
                    >
                      <Eye size={11} />
                      {tr('inspectSkill')}
                    </button>
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </section>

      {selectedSkill && (
        <SkillDetailDrawer
          key={JSON.stringify([session,selectedSkill])}
          sdk={owner.sdk}
          skillName={selectedSkill}
          readOnly={!canManage}
          routes={routes}
          Markdown={owner.sdk.ui?.Markdown}
          locale={locale}
          onClose={() => setSelectedSkill(null)}
          onSaved={(saved) => {
            setStatus(tr('saveDone', { name: saved.summary.name }));
            void load();
          }}
        />
      )}
    </>
  );
}
