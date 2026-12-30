import React, { useCallback, useEffect, useRef, useState } from 'react';
import {
  Cpu,
  Pencil,
  Plug,
  Plus,
  RefreshCw,
  Trash2,
} from 'lucide-react';

import { ConfirmDialog } from '@agistack/ui-primitives';
import type { RemoveMcpServerResponse } from '@agistack/mcp-contracts/generated/RemoveMcpServerResponse';
import { ArgumentEditor, parseArguments, type ArgumentInput } from './ArgumentEditor';
import { managementCapabilities } from './McpProvider';
import { lookupMcpMessage, type McpMessageKey } from './locale';
import type { McpCapabilitiesDto } from '@agistack/mcp-contracts/generated/McpCapabilitiesDto';
import { SlotHost, useI18n, useLocalDraft, usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { AddMcpServerRequest } from '@agistack/mcp-contracts/generated/AddMcpServerRequest';
import type { CapabilitiesStatusDto } from '@agistack/plugin-contracts/generated/CapabilitiesStatusDto';
import type { McpServerSummaryDto } from '@agistack/mcp-contracts/generated/McpServerSummaryDto';

const transportLabels = {
  stdio: 'stdio',
  http: 'Streamable HTTP',
  ws: 'WebSocket',
} as const;

// Connection details may embed credentials even when the bearer field is empty.
// Keep all executable text and endpoints outside the persistence boundary.
function connectionLabel(name: string) {
  return /^[\p{L}\p{N}\p{M} ._-]*$/u.test(name) && !/^bearer\s/i.test(name.trim()) ? name : '';
}

function protocol(value: string) {
  if (/^https?:\/\//i.test(value.trim())) return 'http';
  if (/^wss?:\/\//i.test(value.trim())) return 'ws';
}

function readDraft(value: string) {
  if (!value) return;
  try {
    const entry = JSON.parse(value);
    if (typeof entry?.name === 'string' && typeof entry.transport === 'string' &&
        Object.hasOwn(transportLabels, entry.transport)) {
      return { name: connectionLabel(entry.name), transport: entry.transport };
    }
  } catch { /* Ignore incompatible drafts. */ }
}

export function McpSettingsPanel({ sdk, resources }: {
  sdk: PluginUiSdk;
  resources?: React.ReactNode;
}) {
  const { routes, commands } = sdk;
  const { capabilityGeneration } = usePluginScope(sdk);
  const i18n = useI18n();
  const tr = useCallback(
    (key: McpMessageKey, params?: Record<string, string | number>): string => {
      const hostVal = i18n.t(key, params);
      if (hostVal !== key) return hostVal;
      return lookupMcpMessage(i18n.locale, key, params);
    },
    [i18n],
  );
  const [access, setAccess] = useState<{
    sdk: PluginUiSdk;
    generation?: number;
    value: McpCapabilitiesDto | null;
  }>();
  const current = access?.sdk === sdk && access.generation === capabilityGeneration ? access.value : undefined;
  const canManage = current?.can_manage === true;
  const transports = Object.keys(transportLabels).filter(id => canManage && current?.transports.includes(id));
  const [listing, setListing] = useState<{
    sdk: PluginUiSdk; generation?: number; servers: McpServerSummaryDto[];
  }>();
  const visible = listing?.sdk === sdk && listing.generation === capabilityGeneration;
  const servers = visible ? listing.servers : [];
  const [checking, setChecking] = useState(true);
  const [expanded, setExpanded] = useState(false);
  const [listFailed, setListFailed] = useState(false);
  const toolCount = servers.reduce((sum, server) => sum + server.tool_count, 0);
  const [capabilities, setCapabilities] = useState<CapabilitiesStatusDto | null>(null);
  const [status, setStatus] = useState<string | null>(null);

  const draft = useLocalDraft(sdk, canManage ? 'new-server' : null);
  const lastGrant = useRef<{sdk: PluginUiSdk; clear: () => void} | undefined>(undefined);
  useEffect(() => {
    if (canManage) {
      lastGrant.current = {sdk, clear: () => draft.clear(draft.revision)};
    } else if (current?.can_manage === false && lastGrant.current?.sdk === sdk) {
      // A confirmed revocation invalidates the previous editor. A temporary
      // capability lookup failure should leave its ordinary fields untouched.
      lastGrant.current.clear();
      lastGrant.current = undefined;
    }
  }, [canManage, current, draft, sdk]);
  const [entry, setEntry] = useState<{owner: typeof draft.isCurrent; name: string; transport: string}>();
  const editing = entry?.owner === draft.isCurrent;
  const connection = editing ? entry : readDraft(draft.value);
  const mcpName = connection?.name ?? '';
  const requestedTransport = connection?.transport ?? '';
  const update = (name: string, transport: string) => {
    setEntry({owner: draft.isCurrent, name, transport});
    const label = connectionLabel(name);
    draft.setValue(label || transport !== transports[0] ? JSON.stringify({name: label, transport}) : '');
  };
  const mcpTransport = transports.includes(requestedTransport) ? requestedTransport : transports[0];
  const [mcpCommand, setMcpCommand] = useState('');
  const [mcpArgs, setMcpArgs] = useState<ArgumentInput>({ rows: [] });
  const argv = mcpTransport === 'stdio' ? parseArguments(mcpArgs) : [];
  const [mcpUrl, setMcpUrl] = useState('');
  const [mcpToken, setMcpToken] = useState('');
  const [mcpBusy, setMcpBusy] = useState(false);

  const [removal, setRemoval] = useState<McpServerSummaryDto>();
  const pending = useRef<symbol | null>(null);
  const resetFields = useCallback(() => {
    setEntry(undefined);
    setMcpCommand('');
    setMcpArgs({ rows: [] });
    setMcpUrl('');
    setMcpToken('');
  }, []);
  const revoke = useCallback(() => {
    pending.current = null;
    setRemoval(undefined);
    setMcpBusy(false);
    setExpanded(false);
    setStatus(null);
    resetFields();
  }, [resetFields]);

  useEffect(() => {
    revoke();
    setListing(undefined);
    setListFailed(false);
    return () => { pending.current = null; };
  }, [sdk, revoke, capabilityGeneration]);

  const [attempt, retry] = useState(0);
  useEffect(() => {
    let active = true;
    setRemoval(undefined);
    setMcpToken('');
    setCapabilities(null);
    void managementCapabilities(sdk).catch(() => null).then(value => {
      if (!active) return;
      if (!value?.can_manage) revoke();
      setAccess({ sdk, generation: capabilityGeneration, value });
    });
    if (commands.available('capabilities.status')) {
      void commands.execute<CapabilitiesStatusDto>('capabilities.status').then(value => {
        if (active) setCapabilities(value);
      }).catch(() => {});
    }
    return () => { active = false; };
  }, [sdk, commands, capabilityGeneration, attempt, revoke]);

  const listGeneration = useRef(0);
  const load = useCallback(async () => {
    const generation = ++listGeneration.current;
    setChecking(true);
    try {
      const srv = await routes.fetch<McpServerSummaryDto[]>('/servers');
      if (generation !== listGeneration.current) return;
      if (!Array.isArray(srv) || srv.some(s => !s || typeof s.name !== 'string' || !s.name.trim() ||
          !Number.isSafeInteger(s.tool_count) || s.tool_count < 0) || new Set(srv.map(s => s.name)).size !== srv.length)
        throw Error('Invalid server list');
      setListing({sdk, generation:capabilityGeneration, servers:srv});
      setListFailed(false);
    } catch {
      if (generation !== listGeneration.current) return;
      // A failed read cannot prove that a stale configuration is still removable.
      setListing(undefined);
      setRemoval(undefined);
      setListFailed(true);
    } finally {
      if (generation === listGeneration.current) setChecking(false);
    }
  }, [routes, sdk, capabilityGeneration]);

  useEffect(() => {
    void load();
    return () => { ++listGeneration.current; };
  }, [load, capabilityGeneration]);

  // A revoked grant may still have a request in flight. Only its owner may
  // update the editor, release the lock, or trigger another server listing.
  async function changeServer<T>(request: () => Promise<T>, accepted: (result: T) => string) {
    if (!canManage || pending.current) return;
    const operation = Symbol();
    pending.current = operation;
    setMcpBusy(true);
    try {
      const result = await request();
      if (pending.current !== operation) return;
      setStatus(accepted(result));
    } catch {
      if (pending.current !== operation) return;
      setStatus(tr('mcp.changeUnconfirmed'));
    }
    await load();
    if (pending.current !== operation) return;
    pending.current = null;
    setMcpBusy(false);
  }

  const local = mcpTransport === 'stdio';
  const destination = (local ? mcpCommand : mcpUrl).trim();
  const invalidAddress = destination && (local ? !!protocol(destination) : protocol(destination) !== mcpTransport);
  function urlOrigin(raw: string): string | null {
    try {
      const parsed = new URL(raw.trim());
      return parsed.origin && parsed.origin !== 'null' ? parsed.origin : null;
    } catch {
      return null;
    }
  }
  function editDestination(value:string) {
    const inferred = protocol(value);
    const nextTransport = inferred && transports.includes(inferred) ? inferred : mcpTransport;
    const sameOrigin = !local && nextTransport === mcpTransport && urlOrigin(mcpUrl) !== null && urlOrigin(mcpUrl) === urlOrigin(value);
    if (!sameOrigin) setMcpToken('');
    if (inferred && transports.includes(inferred)) {
      if (inferred !== mcpTransport) update(mcpName, inferred);
      setMcpUrl(value);
    } else if (local) {
      const trimmed = value.trim();
      if (mcpArgs.rows.length === 0 && /\s/.test(trimmed) && !trimmed.includes('\n')) {
        const parts = trimmed.match(/(?:[^\s"']+|"[^"]*"|'[^']*')+/g);
        if (parts && parts.length > 1) {
          const [cmd, ...rest] = parts.map((p) => p.replace(/^['"]|['"]$/g, ''));
          setMcpCommand(cmd);
          setMcpArgs({ rows: rest });
          return;
        }
      }
      setMcpCommand(value);
    } else setMcpUrl(value);
  }

  const handleAddMcp = async (e: React.FormEvent): Promise<void> => {
    e.preventDefault();
    if (!argv || mcpBusy || listFailed || !draft.ready || !canManage || !mcpName.trim() || !transports.includes(mcpTransport)) return;
    if (!destination || invalidAddress) return;
    const req: AddMcpServerRequest = {
      name: mcpName.trim(),
      transport: mcpTransport,
      command: mcpTransport === 'stdio' ? mcpCommand.trim() : null,
      args: argv,
      url: mcpTransport !== 'stdio' ? mcpUrl.trim() : null,
      bearer_token: mcpTransport !== 'stdio' && mcpToken.trim() ? mcpToken.trim() : null,
      call_timeout_ms: 30000,
    };
    const submitted = draft.revision;
    setMcpToken('');
    await changeServer(
      () => routes.fetch<Pick<McpServerSummaryDto, 'name' | 'tool_count'>>('/servers', {
        method: 'POST', body: JSON.stringify(req),
      }),
      added => {
        if (added?.name !== req.name || !Number.isSafeInteger(added.tool_count) || added.tool_count < 0) return tr('mcp.changeUnconfirmed');
        if (draft.isCurrent(submitted)) {
          draft.clear(submitted);
          resetFields();
          setEntry({owner: draft.isCurrent, name:'', transport:mcpTransport});
        }
        return tr('mcp.connected', { name: added.name, count: added.tool_count });
      },
    );
  };

  const handleReloadMcp = (name: string) => changeServer(
    () => routes.fetch<Pick<McpServerSummaryDto, 'name' | 'tool_count'>>(
      `/servers/${encodeURIComponent(name)}/reload`, { method: 'POST' },
    ),
    res => res?.name === name && Number.isSafeInteger(res.tool_count) && res.tool_count >= 0
      ? tr('mcp.reloaded', { name, count: res.tool_count }) : tr('mcp.changeUnconfirmed'),
  );

  const removeServer = () => {
    if (!removal || !servers.includes(removal)) return;
    setRemoval(undefined);
    const {name, sidecar} = removal;
    void changeServer(
      () => routes.fetch<RemoveMcpServerResponse>(
        `/servers/${encodeURIComponent(name)}?sidecar=${!!sidecar}`, { method: 'DELETE' }),
      result => result.name !== name || typeof result.removed !== 'boolean'
        ? tr('mcp.changeUnconfirmed')
        : tr(!result.removed ? 'mcp.alreadyRemoved' : sidecar ? 'mcp.disconnected' : 'mcp.deleted', { name }),
    );
  };

  return (
    <div className="panel-stack">
      {canManage && removal && servers.includes(removal) && (
        <ConfirmDialog open destructive busy={mcpBusy}
          title={tr(removal.sidecar ? 'mcp.confirmDisconnect' : 'mcp.confirmDelete')}
          description={tr(removal.sidecar ? 'mcp.disconnectImpact' : 'mcp.deleteImpact',
            {name: removal.name, count: removal.tool_count})}
          confirmLabel={tr(removal.sidecar ? 'mcp.disconnectNow' : 'mcp.deleteNow')}
          cancelLabel={tr('mcp.cancel')}
          onCancel={() => setRemoval(undefined)} onConfirm={removeServer} />
      )}
      {status && (
        <div>
          <span className="pill neutral" role="status">{status}</span>
        </div>
      )}

      <section className="card">
        <div className="card-title">
          <span className="card-title-left">
            <Plug size={15} />
            {tr('mcp.title')}
          </span>
          <button type="button" className="btn ghost sm" disabled={mcpBusy || checking}
            onClick={() => void load()}>{tr(checking ? 'mcp.checking' : 'mcp.refresh')}</button>
          {visible && <span className="count-badge">
            {tr('mcp.summaryBadge', {
              servers: servers.length,
              serverUnit: tr(servers.length === 1 ? 'mcp.serverOne' : 'mcp.serverMany'),
              tools: toolCount,
              toolUnit: tr(toolCount === 1 ? 'mcp.toolOne' : 'mcp.toolMany'),
            })}
          </span>}
        </div>

        {current === null && <div role="alert">
          {tr('mcp.accessUnconfirmed')}
          <button type="button" className="btn ghost sm" onClick={() => retry(n => n + 1)}>
            {tr('mcp.retry')}
          </button>
        </div>}
        {current && !canManage && <p className="card-subtitle">{tr('mcp.readOnly')}</p>}
        {listFailed ? (
          <div role="alert">
            {tr('mcp.loadError')}
            <button type="button" className="btn ghost sm" onClick={() => void load()}>
              {tr('mcp.retry')}
            </button>
          </div>
        ) : !visible ? null : servers.length === 0 ? (
          <div className="empty-state">
            {tr('mcp.empty')}
          </div>
        ) : (
          <div className="panel-grid-2">
            {servers.map((s) => (
              <article key={s.name} className="sub-card">
                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    alignItems: 'center',
                    gap: 8,
                    flexWrap: 'wrap',
                  }}
                >
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    <strong>{s.name}</strong>
                    <span>{tr(s.enabled === true ? 'mcp.active' : s.enabled === false ? 'mcp.disabled' : 'mcp.unknown')}</span>
                    <span className={s.enabled ? 'pill ok' : 'pill'}>
                      <span className={`status-dot ${s.enabled ? 'ok' : ''}`} />
                      {tr('mcp.transportTools', { transport: s.transport, count: s.tool_count })}
                    </span>
                  </div>
                  {canManage && <div style={{ display: 'inline-flex', gap: 6 }}>
                    {!s.sidecar && transports.includes(s.transport) && <button
                      type="button"
                      className="btn sm"
                      disabled={mcpBusy}
                      onClick={() => {
                        setMcpToken('');
                        update(s.name, s.transport);
                        setExpanded(true);
                      }}
                    >
                      <Pencil size={12} />
                      {tr('mcp.edit')}
                    </button>}
                    {!s.sidecar && <button
                      type="button"
                      className="btn sm"
                      disabled={mcpBusy}
                      onClick={() => void handleReloadMcp(s.name)}
                    >
                      <RefreshCw size={12} />
                      {tr('mcp.reload')}
                    </button>}
                    <button
                      type="button"
                      className="btn sm danger"
                      disabled={mcpBusy}
                      onClick={() => setRemoval(s)}
                    >
                      {s.sidecar ? <Plug size={12} /> : <Trash2 size={12} />}
                      {tr(s.sidecar ? 'mcp.disconnect' : 'mcp.remove')}
                    </button>
                  </div>}
                </div>
                <div className="mono" style={{ color: 'var(--text-muted)', fontSize: 11.5 }}>
                  {Number.isSafeInteger(s.call_timeout_ms) && (
                    s.call_timeout_ms >= 1000 && s.call_timeout_ms % 1000 === 0
                      ? tr('mcp.timeoutSeconds', { seconds: s.call_timeout_ms / 1000 })
                      : tr('mcp.timeout', { ms: s.call_timeout_ms })
                  )}
                </div>
              </article>
            ))}
          </div>
        )}
        {transports.length > 0 && <button type="button" className="btn sm"
          aria-expanded={expanded} disabled={mcpBusy}
          onClick={() => { setExpanded(!expanded); setMcpToken(''); }}>
          {tr(expanded ? 'mcp.close' : 'mcp.add')}
        </button>}
        {transports.length > 0 && expanded && connectionLabel(mcpName) !== mcpName && (
          <p className="card-subtitle">{tr('mcp.localOnly')}</p>
        )}
        {transports.length > 0 && expanded && !editing && connection && (
          <p className="card-subtitle">{tr('mcp.restored')}</p>
        )}
        {transports.length > 0 && expanded && <form onSubmit={(e) => void handleAddMcp(e)} className="plugin-form-grid">
          <div className="form-row">
            <span className="form-label">{tr('mcp.serverNameLabel')}</span>
            <input
              aria-label={tr('mcp.serverNameAria')}
              disabled={mcpBusy}
              className="text-input"
              placeholder={tr('mcp.serverNamePlaceholder')}
              value={mcpName}
              onChange={(e) => update(e.target.value, mcpTransport)}
              required
            />
          </div>
          <div className="form-row">
            <span className="form-label">{tr('mcp.transportLabel')}</span>
            <select
              aria-label={tr('mcp.transportAria')}
              disabled={mcpBusy}
              className="select-input"
              value={mcpTransport}
              onChange={(e) => { setMcpToken(''); update(mcpName, e.target.value); }}
            >
              {transports.map(transport => <option value={transport} key={transport}>
                {transportLabels[transport as keyof typeof transportLabels]}
              </option>)}
            </select>
          </div>
          {mcpTransport === 'stdio' ? (
            <>
              <div className="form-row">
                <span className="form-label">{tr('mcp.commandLabel')}</span>
                <input
                  aria-label={tr('mcp.commandAria')}
                  disabled={mcpBusy}
                  className="text-input mono"
                  placeholder={tr(transports.length > 1 ? 'mcp.commandHint' : 'mcp.commandPlaceholder')}
                  value={mcpCommand}
                  onChange={(e) => editDestination(e.target.value)}
                  required
                />
              </div>
              <div className="form-row">
                <span className="form-label">{tr('mcp.argsLabel')}</span>
                <ArgumentEditor value={mcpArgs} change={setMcpArgs} disabled={mcpBusy}
                  label={tr('mcp.argsAria')} tr={tr} />
              </div>
            </>
          ) : (
            <>
              <div className="form-row">
                <span className="form-label">{tr('mcp.endpointUrlLabel')}</span>
                <input
                  aria-label={tr('mcp.endpointUrlAria')}
                  disabled={mcpBusy}
                  className="text-input mono"
                  placeholder={mcpTransport === 'http' ? 'https://.../mcp' : 'wss://.../mcp'}
                  value={mcpUrl}
                  onChange={(e) => editDestination(e.target.value)}
                  required
                />
              </div>
              <div className="form-row">
                <span className="form-label">{tr('mcp.bearerTokenLabel')}</span>
                <input
                  aria-label={tr('mcp.bearerTokenAria')}
                  disabled={mcpBusy}
                  className="text-input"
                  type="password"
                  placeholder={tr('mcp.optionalPlaceholder')}
                  value={mcpToken}
                  onChange={(e) => setMcpToken(e.target.value)}
                />
              </div>
            </>
          )}
          {invalidAddress && <span role="alert">{tr('mcp.invalidAddress')}</span>}
          <button type="submit" className="btn primary" disabled={!destination || !!invalidAddress || !argv || mcpBusy || listFailed || !draft.ready || !mcpName.trim()}>
            <Plus size={14} />
            {tr('mcp.connectAction')}
          </button>
        </form>}
      </section>

      {resources ?? <SlotHost name="workspace.resources" props={{}} />}

      {capabilities && (
        <details className="card" data-testid="capabilities-summary">
          <summary className="card-title" style={{ cursor: 'pointer' }}>
            <span className="card-title-left">
              <Cpu size={15} />
              {tr('mcp.capabilitiesTitle')}
            </span>
            <span className="pill neutral">
              {tr('mcp.sandboxBadge', { backend: capabilities.sandbox_backend })}
            </span>
          </summary>
          <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
            <span className={capabilities.lsp_active ? 'pill ok' : 'pill'}>
              {tr('mcp.lspStatus', {
                state: capabilities.lsp_active ? (capabilities.lsp_language ?? tr('mcp.stateActive')) : tr('mcp.stateIdle'),
              })}
            </span>
            <span className={capabilities.docker_available ? 'pill ok' : 'pill'}>
              {tr('mcp.dockerStatus', {
                state: capabilities.docker_available ? tr('mcp.stateAvailable') : tr('mcp.stateUnavailable'),
              })}
            </span>
            <span className={capabilities.browser_mounted ? 'pill ok' : 'pill'}>
              {tr('mcp.browserStatus', {
                state: capabilities.browser_mounted ? tr('mcp.stateMounted') : tr('mcp.stateOff'),
              })}
            </span>
            <span className={capabilities.cua_mounted ? 'pill ok' : 'pill'}>
              {tr('mcp.cuaStatus', {
                state: capabilities.cua_mounted ? tr('mcp.stateMounted') : tr('mcp.stateOff'),
              })}
            </span>
            <span className={capabilities.vector_index_enabled ? 'pill ok' : 'pill'}>
              {tr('mcp.vectorStatus', {
                state: capabilities.vector_index_enabled ? tr('mcp.stateOn') : tr('mcp.stateOff'),
              })}
            </span>
          </div>
        </details>
      )}
    </div>
  );
}
