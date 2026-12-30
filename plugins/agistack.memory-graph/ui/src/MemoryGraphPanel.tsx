import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Brain, Network, Pencil, Plus, Search, Sparkles, Trash2 } from 'lucide-react';
import { useI18n, useLocalDraft, usePluginScope } from '@agistack/plugin-ui-sdk';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { DistillationReview, type SelectedModel } from './DistillationReview';
import { ConfirmDialog } from '@agistack/ui-primitives';

import type { CreateMemoryRequest } from '@agistack/memory-graph-contracts/generated/CreateMemoryRequest';
import type { DistillSessionResponse } from '@agistack/plugin-contracts/generated/DistillSessionResponse';
import { useMemoryReads } from './useMemoryReads';
import type { MemoryWriteDto } from '@agistack/memory-graph-contracts/generated/MemoryWriteDto';
import type { MemoryItemDto } from '@agistack/memory-graph-contracts/generated/MemoryItemDto';
import { lookupMemoryGraphMessage } from './locale';
import type { MemoryGraphMessageKey } from './locale';

type Translator = (key: MemoryGraphMessageKey, params?: Record<string, string | number>) => string;

type Mutation = 'save' | 'edit' | 'delete' | 'distill';
type Outcome = { tone: 'ok' | 'warn' | 'err'; text: string; needsCheck?: Mutation | 'graph' };

function agentUnavailable(error: unknown): boolean {
  if (
    error &&
    typeof error === 'object' &&
    'status' in error &&
    error.status === 503 &&
    'bodyText' in error &&
    typeof error.bodyText === 'string'
  ) {
    try {
      return JSON.parse(error.bodyText)?.code === 'agent_unavailable';
    } catch {
      // Do not display the raw response body.
    }
  }
  return false;
}

const emptyNote = {title:'', content:'', tags:''};
function readNote(value: string) {
  if (value) {
    try {
      const {title, content, tags} = JSON.parse(value);
      if (typeof title === 'string' && typeof content === 'string' && typeof tags === 'string') {
        return {title, content, tags};
      }
    } catch { /* Ignore a damaged or unsupported local record. */ }
  }
  return emptyNote;
}

export function MemoryGraphPanel({ sdk }: { sdk: PluginUiSdk }): React.JSX.Element {
  const { routes, auth } = sdk;
  const { sessionId: activeSessionId, memoryReview:review, locale: scopeLocale, capabilityGeneration } = usePluginScope(sdk);
  const i18n = useI18n();
  const activeLocale = scopeLocale || i18n.locale;
  const tr = useCallback<Translator>(
    (key, params) => {
      const hostVal = i18n.t(key, params);
      if (hostVal !== key) return hostVal;
      return lookupMemoryGraphMessage(activeLocale, key, params);
    },
    [i18n, activeLocale],
  );
  const principal = auth.getPrincipal();
  const resolvedProjectId = principal?.tenant_id?.trim() || '';
  const owner = JSON.stringify([
    resolvedProjectId, principal?.project_id, principal?.user_id, activeSessionId,
  ]);
  const access = JSON.stringify([owner, principal?.role, principal?.permissions, capabilityGeneration]);
  const writePermission = sdk.pluginId + ':write';
  const canWrite = !!principal && (principal.role === 'superadmin' || ['local_ipc','system'].includes(principal.auth_method) ||
    principal.permissions.some(p=>p===writePermission || (p.endsWith('*') && writePermission.startsWith(p.slice(0,-1)))));
  const [creating,setCreating]=useState<boolean>();
  const [showGraph,setShowGraph]=useState(false);
  const [reviewOpen,setReviewOpen]=useState<boolean>();
  const [query, setQuery] = useState('');
  const composingRef = useRef(false);
  const searchTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const note = useLocalDraft(sdk, 'new-memory:' + owner);
  const [pendingDelete, setPendingDelete] = useState<MemoryItemDto | null>(null);
  const [editingMemory, setEditingMemory] = useState<{
    id: string;
    title: string;
    content: string;
    tags: string;
  } | null>(null);
  const [busy, setBusy] = useState<Mutation | null>(null);
  const [outcome, setOutcome] = useState<Outcome | null>(null);
  const [checking, setChecking] = useState(false);
  const generation = useRef(0);
  const onDenied = useCallback(() => {
    generation.current++;
    setPendingDelete(null);
    setEditingMemory(null);
    setChecking(false);
    setBusy(null);
    setOutcome(previous => previous?.needsCheck ? previous : null);
  }, []);
  const reads = useMemoryReads(sdk, resolvedProjectId, owner, access, activeLocale, onDenied);
  const { denied } = reads;
  // A previous session's local note must not appear before access is verified.
  const editable = canWrite && !denied && note.ready && (!sdk.drafts || reads.verified);
  const {title, content, tags} = editable ? readNote(note.value) : emptyNote;
  function edit(field: keyof typeof emptyNote, value: string) {
    if (!editable) return;
    note.setValue(previous => {
      const updated = {...readNote(previous), [field]:value};
      return Object.values(updated).some(Boolean) ? JSON.stringify(updated) : '';
    });
  }
  const memories = reads.memories.status === 'ready' ? reads.memories.value : null;
  const graph = reads.graph.status === 'ready' ? reads.graph.value : null;
  const project = resolvedProjectId || graph?.project_id || tr('memory.defaultProject');
  const creatingNote = canWrite && !denied && (creating ?? (editable && !!note.value));
  const canReview = !!activeSessionId && canWrite && !denied && (!review || review.canReview);
  const reviewing = canReview && (reviewOpen ?? (review?.reviewing || review?.phase==='uncertain'));
  const writesDisabled = !canWrite || review?.phase==='pending' || !!busy || checking || !!outcome?.needsCheck || denied;

  const nodeById = useMemo(
    () => new Map((graph?.nodes ?? []).map((n) => [n.uuid, n])),
    [graph],
  );

  useLayoutEffect(() => {
    setBusy(null);
    setChecking(false);
    setPendingDelete(null);
    setEditingMemory(null);
    return () => { generation.current++; };
  }, [sdk, access]);

  useLayoutEffect(() => {
    setOutcome(null);
    setQuery('');
    setReviewOpen(undefined);
    setCreating(undefined);
    setEditingMemory(null);
    setShowGraph(false);
  }, [sdk, owner]);

  const submitSearchNow = useCallback(
    (term: string) => {
      if (searchTimerRef.current !== null) {
        clearTimeout(searchTimerRef.current);
        searchTimerRef.current = null;
      }
      void reads.search(term);
    },
    [reads.search],
  );

  useEffect(() => {
    if (denied || checking || composingRef.current) return;
    if (query === reads.submitted.current) return;
    searchTimerRef.current = setTimeout(() => {
      searchTimerRef.current = null;
      void reads.search(query);
    }, 220);
    return () => {
      if (searchTimerRef.current !== null) {
        clearTimeout(searchTimerRef.current);
        searchTimerRef.current = null;
      }
    };
  }, [query, denied, checking, reads.search, reads.submitted]);

  async function check() {
    if (checking || busy) return;
    const started = generation.current;
    const uncertain = outcome?.needsCheck;
    if (!uncertain) {
      void reads.reload(reads.submitted.current, denied, 'check');
      return;
    }
    setChecking(true);
    if (uncertain==='distill' || uncertain==='graph') setShowGraph(true);
    const { listOk, graphOk } = await reads.reload(reads.submitted.current,
      denied || uncertain === 'distill' || uncertain === 'graph', 'check');
    if (generation.current !== started) return;
    setChecking(false);
    if (listOk && graphOk) setOutcome(null);
    else if (listOk) setOutcome(previous => previous && { ...previous, needsCheck: 'graph' });
  }

  async function retryGraph() {
    const started = generation.current;
    const verified = await reads.retryGraph();
    if (verified && generation.current === started && outcome?.needsCheck === 'graph') {
      setOutcome(null);
    }
  }

  async function write(kind: Mutation, perform: () => Promise<Outcome>) {
    if (writesDisabled) return;
    const started = generation.current;
    const current = () =>
      generation.current === started && sdk.scope.getSnapshot().sessionId === activeSessionId;
    setBusy(kind);
    setOutcome(null);
    try {
      const result = await perform();
      if (!current()) return;
      setOutcome(result);
      if (kind === 'save') note.clear(note.revision);
      void reads.reload(reads.submitted.current, kind === 'distill' && showGraph, 'auto');
    } catch (error) {
      if (!current()) return;
      if (error && typeof error === 'object' && 'status' in error) {
        if (error.status === 401) { reads.revoke(); return; }
        if (error.status === 403) {
          setOutcome({ tone: 'err', text: tr('memory.writeDenied') });
          return;
        }
      }
      if (kind==='distill' && review) {
        if (sdk.scope.getSnapshot().memoryReview?.phase !== 'uncertain') {
          setOutcome({tone:'err',text:tr('memory.unavailable')});
        }
        return;
      }
      const unavailable = kind === 'distill' && agentUnavailable(error);
      const messages = {
        save: tr('memory.saveUnconfirmed'),
        edit: tr('memory.saveUnconfirmed'),
        delete: tr('memory.deleteUnconfirmed'),
        distill: unavailable
          ? tr('memory.distillAgentUnavailable')
          : tr('memory.distillUnconfirmed'),
      };
      setOutcome({ tone: 'err', text: messages[kind], needsCheck: unavailable ? undefined : kind });
    } finally {
      if (current()) setBusy(null);
    }
  }

  function handleCreate(e: React.FormEvent) {
    e.preventDefault();
    if (!title.trim() || !content.trim()) return;
    void write('save', async () => {
      const saved = await routes.fetch<MemoryWriteDto>('/memories', {
        method: 'POST',
        body: JSON.stringify({
          project_id: resolvedProjectId || graph?.project_id || '',
          title: title.trim(),
          content: content.trim(),
          tags: tags
            .split(',')
            .map((t) => t.trim())
            .filter(Boolean),
        } satisfies CreateMemoryRequest),
      });
      if (resolvedProjectId && saved.project_id !== resolvedProjectId) throw new Error();
      if (saved.index_status === 'embedding_failed' || saved.index_status === 'index_failed') {
        return {
          tone: 'warn',
          text: tr('memory.savedIndexFailed'),
        };
      }
      if (saved.index_status === 'superseded') {
        return {
          tone: 'warn',
          text: tr('memory.savedNewerChange'),
        };
      }
      return { tone: 'ok', text: tr('memory.saved') };
    });
  }

  function handleUpdate(e: React.FormEvent) {
    e.preventDefault();
    if (!editingMemory || !editingMemory.title.trim() || !editingMemory.content.trim()) return;
    const target = editingMemory;
    void write('edit', async () => {
      const saved = await routes.fetch<MemoryWriteDto>(`/memories/${encodeURIComponent(target.id)}`, {
        method: 'PUT',
        body: JSON.stringify({
          project_id: '',
          title: target.title.trim(),
          content: target.content.trim(),
          tags: target.tags
            .split(',')
            .map((t) => t.trim())
            .filter(Boolean),
        } satisfies CreateMemoryRequest),
      });
      if (resolvedProjectId && saved.project_id !== resolvedProjectId) throw new Error();
      setEditingMemory(null);
      if (saved.index_status === 'embedding_failed' || saved.index_status === 'index_failed') {
        return { tone: 'warn', text: tr('memory.savedIndexFailed') };
      }
      if (saved.index_status === 'superseded') {
        return { tone: 'warn', text: tr('memory.savedNewerChange') };
      }
      return { tone: 'ok', text: tr('memory.saved') };
    });
  }

  function handleDelete(id: string) {
    void write('delete', async () => {
      const result = await routes.fetch<{ deleted: boolean }>(
        `/memories/${encodeURIComponent(id)}`,
        {
          method: 'DELETE',
        },
      );
      if (!result.deleted) {
        return { tone: 'warn', text: tr('memory.notFound') };
      }
      return { tone: 'ok', text: tr('memory.deleted') };
    });
  }

  function handleConfirmDelete() {
    const target = pendingDelete;
    setPendingDelete(null);
    if (target) handleDelete(target.id);
  }

  function handleDistill(model?:SelectedModel) {
    if (!activeSessionId || !canReview || (review && !model)) return;
    void write('distill', async () => {
      const res = review
        ? await sdk.commands.execute<DistillSessionResponse>('memory.submit',{sessionId:activeSessionId,model,project:review.project})
        : await routes.fetch<DistillSessionResponse>(
        `/distill/${encodeURIComponent(activeSessionId)}`,
        { method: 'POST' },
      );
      if (res.session_id !== activeSessionId) throw new Error();
      const summary = res.skipped
        ? tr('memory.distillSkippedShort')
        : tr('memory.distillSummary', { memories: res.memories_saved, edges: res.graph_edges_upserted, ms: res.latency_ms });
      const warning = res.index_failures
        ? tr('memory.indexFailures', { count: res.index_failures })
        : '';
      return { tone: warning ? 'warn' : 'ok', text: summary + warning };
    });
  }

  return (
    <div className="panel-stack memory-panel">
      {outcome && !denied && (
        <div role={outcome.tone === 'err' ? 'alert' : 'status'} className={`pill ${outcome.tone}`}>
          {outcome.text}
        </div>
      )}
      {(denied || outcome?.needsCheck) && (
        <div className="memory-retry">
          {denied && <span role="alert">{tr('memory.denied')}</span>}
          <button type="button" className="btn sm" disabled={!!busy || checking} onClick={() => void check()}>
            {tr('memory.refresh')}
          </button>
        </div>
      )}

      <div style={{ display: 'flex', gap: 8, flexWrap:'wrap' }}>
        <div className="sidebar-search" style={{ flex: "1 1 190px" }}>
          <Search size={13} className="sidebar-search-icon" />
          <input
            className="text-input"
            style={{ width: '100%', paddingLeft: 32 }}
            type="search"
            aria-label={tr('memory.searchPlaceholder')}
            disabled={denied || checking}
            placeholder={tr('memory.searchPlaceholder')}
            value={query}
            onCompositionStart={() => {
              composingRef.current = true;
            }}
            onCompositionEnd={(e) => {
              composingRef.current = false;
              setQuery(e.currentTarget.value);
            }}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && !e.nativeEvent.isComposing) submitSearchNow(query);
            }}
          />
        </div>
        <button
          type="button"
          className="btn"
          disabled={denied || checking}
          onClick={() => submitSearchNow(query)}
        >
          <Search size={13} />
          {tr('memory.search')}
        </button>
        {canWrite && !denied && <button className="btn" type="button" aria-expanded={creatingNote}
          onClick={()=>setCreating(!creatingNote)}><Plus size={14}/>{tr('memory.saveCardTitle')}</button>}
        {canReview && <button className="btn" type="button" aria-expanded={!!reviewing}
          onClick={()=>setReviewOpen(!reviewing)}><Sparkles size={13}/>{tr('memory.review')}</button>}
        {!denied && <button className="btn" type="button" aria-expanded={showGraph}
          onClick={()=>{
            if (!showGraph) void reads.retryGraph();
            setShowGraph(!showGraph);
          }}><Network size={14}/>{tr('memory.graphTitle')}</button>}
      </div>
      {canReview && !reviewing && review?.phase==='pending' && <span role="status">{tr('memory.distilling')}</span>}
      {canReview && review?.phase==='done' && !outcome && <span role="status">
        {review.skipped ? tr('memory.distillSkippedShort') : tr('memory.previous',{memories:review.memories ?? 0,edges:review.edges ?? 0})}
        {!!review.indexFailures && tr('memory.indexFailures',{count:review.indexFailures})}
      </span>}
      {reviewing && activeSessionId && <DistillationReview key={access} sdk={sdk} tr={tr} review={review}
        sessionId={activeSessionId} project={review?.project ?? project} disabled={writesDisabled || !reads.verified && !!review}
        busy={busy==='distill'} submit={handleDistill} check={async()=>{
          setShowGraph(true);
          const {listOk,graphOk}=await reads.reload(reads.submitted.current,true,'check');
          return listOk && graphOk;
        }}/>}
      {creatingNote && <section className="card">
        <div className="card-title">{tr('memory.target',{project})}</div>
        <form onSubmit={handleCreate}>
          <fieldset
            disabled={writesDisabled || !editable}
            style={{
              minWidth: 0,
              display: 'flex',
              flexDirection: 'column',
              gap: 10,
              padding: 0,
              border: 0,
              margin: 0,
            }}
          >
            <input
              className="text-input"
              aria-label={tr('memory.titlePlaceholder')}
              placeholder={tr('memory.titlePlaceholder')}
              value={title}
              onChange={(e) => edit('title', e.target.value)}
            />
            <textarea
              className="text-area"
              rows={2}
              aria-label={tr('memory.contentPlaceholder')}
              placeholder={tr('memory.contentPlaceholder')}
              value={content}
              onChange={(e) => edit('content', e.target.value)}
            />
            <div style={{ display: 'flex', gap: 8 }}>
              <input
                className="text-input"
                style={{ flex: 1, minWidth: 0 }}
                aria-label={tr('memory.tagsPlaceholder')}
                placeholder={tr('memory.tagsPlaceholder')}
                value={tags}
                onChange={(e) => edit('tags', e.target.value)}
              />
              <button
                type="submit"
                className="btn primary"
                disabled={!title.trim() || !content.trim()}
              >
                <Plus size={14} />
                {tr('memory.save')}
              </button>
            </div>
          </fieldset>
        </form>
      </section>}

      <div className={showGraph ? 'panel-grid-2' : 'panel-stack'}>
        <section className="card" aria-label={tr('memory.memoriesTitle')}>
          <div className="card-title">
            <span className="card-title-left">
              <Brain size={15} />
              {tr('memory.memoriesTitle')}
            </span>
            {memories && <span className="count-badge" role={memories.length ? 'status' : undefined} aria-label={tr('memory.results', { count: memories.length })}>
              {memories.length}
            </span>}
          </div>
          {reads.memories.status === 'loading' && <div role="status">
            {tr(reads.submitted.current ? 'memory.searching' : 'memory.loading')}
          </div>}
          {reads.memories.status === 'failed' && <div className="memory-retry">
            <span role="alert">{tr('memory.listFailed')}</span>
            {!outcome?.needsCheck && <button type="button" className="btn sm" disabled={checking}
              onClick={() => void check()}>{tr('memory.refresh')}</button>}
          </div>}
          {memories?.length === 0 ? (
            <div role="status" className="empty-state">
              {tr(reads.submitted.current ? 'memory.noMatch' : 'memory.noMemories')}
            </div>
          ) : (
            memories?.map((m) => (
              <article key={m.id} className="sub-card">
                {editingMemory?.id === m.id ? (
                  <form onSubmit={handleUpdate} style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                    <input
                      className="text-input"
                      aria-label={tr('memory.titlePlaceholder')}
                      value={editingMemory.title}
                      disabled={writesDisabled}
                      onChange={(e) => setEditingMemory({ ...editingMemory, title: e.target.value })}
                    />
                    <textarea
                      className="text-area"
                      rows={2}
                      aria-label={tr('memory.contentPlaceholder')}
                      value={editingMemory.content}
                      disabled={writesDisabled}
                      onChange={(e) => setEditingMemory({ ...editingMemory, content: e.target.value })}
                    />
                    <input
                      className="text-input"
                      aria-label={tr('memory.tagsPlaceholder')}
                      value={editingMemory.tags}
                      disabled={writesDisabled}
                      onChange={(e) => setEditingMemory({ ...editingMemory, tags: e.target.value })}
                    />
                    <div style={{ display: 'flex', gap: 6, justifyContent: 'flex-end' }}>
                      <button
                        type="button"
                        className="btn ghost sm"
                        disabled={busy !== null}
                        onClick={() => setEditingMemory(null)}
                      >
                        {tr('memory.cancel')}
                      </button>
                      <button
                        type="submit"
                        className="btn primary sm"
                        disabled={writesDisabled || !editingMemory.title.trim() || !editingMemory.content.trim()}
                      >
                        {tr('memory.save')}
                      </button>
                    </div>
                  </form>
                ) : (
                  <>
                    <div
                      style={{
                        display: 'flex',
                        justifyContent: 'space-between',
                        alignItems: 'center',
                        gap: 8,
                      }}
                    >
                      <strong>{m.title}</strong>
                      {canWrite && (
                        <div style={{ display: 'inline-flex', gap: 4 }}>
                          <button
                            type="button"
                            className="btn ghost sm"
                            data-testid={`memory-edit-${m.id}`}
                            disabled={writesDisabled}
                            onClick={() =>
                              setEditingMemory({
                                id: m.id,
                                title: m.title,
                                content: m.content,
                                tags: m.tags.join(', '),
                              })
                            }
                            aria-label={activeLocale.toLowerCase().startsWith('zh') ? `编辑 ${m.title}` : `Edit ${m.title}`}
                          >
                            <Pencil size={12} />
                          </button>
                          <button
                            type="button"
                            className="btn sm danger"
                            disabled={writesDisabled}
                            onClick={() => setPendingDelete(m)}
                            aria-label={tr('memory.deleteAriaLabel', { title: m.title })}
                          >
                            <Trash2 size={12} />
                          </button>
                        </div>
                      )}
                    </div>
                    <div style={{ color: 'var(--text-secondary)', fontSize: 13 }}>{m.content}</div>
                    {m.tags.length > 0 && (
                      <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                        {m.tags.map((tag) => (
                          <span key={tag} className="pill">
                            {tag}
                          </span>
                        ))}
                      </div>
                    )}
                  </>
                )}
              </article>
            ))
          )}
        </section>

        {showGraph && !denied && <section className="card" aria-label={tr('memory.graphTitle')}>
          <div className="card-title">
            <span className="card-title-left">
              <Network size={15} />
              {tr('memory.graphTitle')}
            </span>
            {graph && <span className="pill violet">
              {tr('memory.graphCounts', { nodes: graph.nodes.length, edges: graph.edges.length })}
            </span>}
          </div>
          {reads.graph.status === 'loading' && <div role="status">{tr('memory.loadingGraph')}</div>}
          {reads.graph.status === 'failed' && <div className="memory-retry">
            <span role="alert">{tr('memory.graphFailed')}</span>
            <button type="button" className="btn sm" disabled={checking}
              onClick={() => void retryGraph()}>{tr('memory.retryGraph')}</button>
          </div>}
          {graph && (graph.nodes.length === 0 ? (
            <div role="status" className="empty-state">{tr('memory.noGraphEntities')}</div>
          ) : (
            <>
              <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                {graph.nodes.map((n) => (
                  <div key={n.uuid} className="graph-node-row">
                    <div
                      style={{ display: 'inline-flex', alignItems: 'center', gap: 8, minWidth: 0 }}
                    >
                      <strong className="mono" style={{ color: 'var(--text-primary)' }}>
                        {n.name}
                      </strong>
                      <span className="pill violet">{n.entity_type}</span>
                    </div>
                    {n.summary && (
                      <span
                        style={{
                          color: 'var(--text-secondary)',
                          fontSize: 12,
                          overflowWrap: 'anywhere',
                        }}
                      >
                        {n.summary}
                      </span>
                    )}
                  </div>
                ))}
              </div>
              {graph.edges.length > 0 && (
                <div className="graph-edges-ledger">
                  <div className="form-label" style={{ color: 'var(--text-muted)' }}>
                    {tr('memory.edgesLedgerTitle')}
                  </div>
                  {graph.edges.map((e) => {
                    const sourceName = nodeById.get(e.source_uuid)?.name ?? e.source_uuid;
                    const targetName = nodeById.get(e.target_uuid)?.name ?? e.target_uuid;
                    return (
                      <div key={e.uuid} className="graph-edge-line">
                        <span style={{ color: 'var(--text-primary)' }} title={e.source_uuid}>
                          {sourceName}
                        </span>{' '}
                        <span style={{ color: 'var(--violet)' }}>--[{e.relation_type}]--&gt;</span>{' '}
                        <span style={{ color: 'var(--success-text)' }} title={e.target_uuid}>
                          {targetName}
                        </span>
                        : {e.fact}
                      </div>
                    );
                  })}
                </div>
              )}
            </>
          ))}
        </section>}
      </div>

      <ConfirmDialog
        open={pendingDelete !== null}
        destructive
        busy={busy === 'delete'}
        title={tr('memory.confirmDeleteTitle')}
        description={
          pendingDelete
            ? tr('memory.confirmDeleteDescription', { title: pendingDelete.title })
            : undefined
        }
        confirmLabel={tr('memory.confirmDeleteAction')}
        cancelLabel={tr('memory.cancel')}
        onConfirm={handleConfirmDelete}
        onCancel={() => setPendingDelete(null)}
      />
    </div>
  );
}
