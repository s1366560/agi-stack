import type { UploadStaged } from './useWorkspaceDraft';
import { useAgentPorts } from './ports';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  ArrowDown,
  Command,
  Download,
  GitBranch,
  GitFork,
  PanelLeft,
  PanelRight,
  PanelBottom,
} from 'lucide-react';
import { useShallow } from 'zustand/react/shallow';

import { useRetryTurn } from './useRetryTurn';
import { useApprovalQueue } from './useApprovalQueue';
import { ApprovalCard } from './ApprovalCard';
import { useAskUserUiState, type ResolveApprovalHandler } from './useAskUserUiState';
import { ChatStatusCards } from './ChatStatusCards';
import { ModelNotice } from './composer/ModelNotice';
import { ComposerDock } from './composer/ComposerDock';
import { ComposerGate } from './composer/ComposerGate';
import { MarkdownBody } from '@agistack/ui-primitives';
import { useComposerDraft } from './composer/useComposerDraft';
import { ActionPopover } from './ActionPopover';
import { CopySessionId } from './CopySessionId';
import { useAgentRuntime } from './AgentRuntimeContext';
import { useVisibleReviews } from './useReviewNotifications';
import { ToolReview } from './ToolReview';
import { TurnProgress } from './ResumeTurn';
import { ReviewProgress, SupervisionPanel } from './SupervisionPanel';
import { reviewHistory } from './supervision';
import { DeliveryNotice } from './DeliveryNotice';
import { download } from './media';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { sessionNames } from '@agistack/plugin-ui-sdk/session-names';
import { translateLocal } from './locale';
import { isZeroBasedHistory, projectDisplayTimelineTurns } from './sessionApprovalProjection';
import {
  sessionPreset,
  useSessionStore,
  type PendingUserInput,
  type ResolvingApproval,
} from './sessionStore';
import { SlotHost } from '@agistack/plugin-ui-sdk';
import { RunningStatus, UserAttachments } from './timeline/MessagePrimitives';
import { IncrementalTimelineAssembler } from './timeline/incrementalTimeline';
import { TimelineHistoryLoader } from './timeline/TimelineHistoryLoader';
import { TimelineTurnView } from './timeline/TimelineTurnView';
import { TurnNavigator } from './timeline/TurnNavigator';
import { useChatScroll } from './timeline/useChatScroll';
import type { TimelineTurn } from './timeline/timelineAssembler';

import type { LlmNetworkErrorDto } from '@agistack/plugin-contracts/generated/LlmNetworkErrorDto';
import type { AttachmentMetaDto } from '@agistack/plugin-contracts/generated/AttachmentMetaDto';
import type { PendingApprovalDto } from '@agistack/plugin-contracts/generated/PendingApprovalDto';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import { StarterActions } from './StarterActions';
import { useLineage } from './useLineage';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';

export interface ChatWorkbenchProps {
  sdk: PluginUiSdk;
  notificationButton?: React.ReactNode;
  storageWarning?: React.ReactNode;
  onSend: (message: string, attachmentIds?: string[], upload?: UploadStaged) => void | Promise<boolean | void>;
  onSteer: (message: string, turn?: number) => void | Promise<boolean | void>;
  onCancel: (turn?: number) => void;
  onFork: (atSeq?: number) => void;
  onResolveApproval?: ResolveApprovalHandler;
  onOpenPermissionsSettings?: () => void;
  onChangeExecutionMode?: (mode: 'execute' | 'plan') => void;
  onApprovePlan?: (approve: boolean, feedback?: string) => void | Promise<void>;
  onSelectSession?: (sessionId: string) => void;
  onReloadWorkspace?: () => void;
  onOpenCommandPalette?: () => void;
  onOpenModelsSettings?: (error?: LlmNetworkErrorDto) => void;
  onOpenFile?: (path: string, line?: number) => void;
  onOpenChanges?: (path?: string, folderRoot?: string) => void;
  sidebarOpen?: boolean;
  onToggleSidebar?: () => void;
  rightbarOpen?: boolean;
  onToggleRightbar?: () => void;
  onToggleBottom?: () => void;
}

const EMPTY_EVENTS: SessionEventDto[] = [];
const EMPTY_APPROVALS: PendingApprovalDto[] = [];
const EMPTY_RESOLVING_APPROVALS: Record<string, ResolvingApproval> = {};
const EMPTY_ATTACHMENTS: AttachmentMetaDto[] = [];
const EMPTY_PENDING_INPUTS: PendingUserInput[] = [];

export function ChatWorkbench({
  sdk,
  notificationButton,
  storageWarning,
  onSend,
  onSteer,
  onCancel,
  onFork,
  onResolveApproval,
  onOpenPermissionsSettings,
  onChangeExecutionMode: changeModeOverride,
  onApprovePlan,
  onSelectSession,
  onReloadWorkspace,
  onOpenCommandPalette,
  onOpenModelsSettings,
  onOpenFile,
  onOpenChanges,
  sidebarOpen = true,
  onToggleSidebar,
  rightbarOpen = false,
  onToggleRightbar,
  onToggleBottom,
}: ChatWorkbenchProps): React.JSX.Element {
  const { t, locale } = useI18n();
  const { reviews: reviewInbox, waitingForSession, restoreIssue, retryRestore, handleLoadOlderEvents, localSession, editDraft } = useAgentRuntime();
  const routes = sdk.routes;
  const { mode: savedMode, pendingApproval: hasPendingPlan, planGate, todoCount, changeMode, PlanReviewCard, workspace, media } = useAgentPorts();
  const executionMode = localSession?.mode ?? savedMode;
  const onChangeExecutionMode = localSession && changeMode
    ? (mode:'execute'|'plan') => editDraft?.({mode}) : changeModeOverride ?? changeMode;
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);

  const {
    activeSessionId,
    activeSummary,
    events,
    hasMoreEvents,
    oldestEventSeq,
    loadingOlderEvents,
    snapshot,
    approvals,
    resolvingApprovals,
    sessionAttachments,
    streaming,
    pendingInputs,
    presets,
    selectedPresetId: recordedPreset,
    permissionPreset,
    setSelectedPresetId,
  } = useSessionStore(
    useShallow((s) => {
      const sid = s.activeSessionId;
      return {
        activeSessionId: sid,
        activeSummary: sid ? s.sessionSummaries[sid] : undefined,
        events: sid ? (s.eventsBySession[sid] ?? EMPTY_EVENTS) : EMPTY_EVENTS,
        hasMoreEvents: sid ? Boolean(s.hasMoreEventsBySession[sid]) : false,
        oldestEventSeq: sid ? (s.oldestEventSeqBySession[sid] ?? null) : null,
        loadingOlderEvents: sid ? Boolean(s.loadingOlderEventsBySession[sid]) : false,
        snapshot: sid ? s.snapshotsBySession[sid] : undefined,
        approvals: sid ? (s.approvalsBySession[sid] ?? EMPTY_APPROVALS) : EMPTY_APPROVALS,
        resolvingApprovals: sid
          ? (s.resolvingApprovalsBySession[sid] ?? EMPTY_RESOLVING_APPROVALS)
          : EMPTY_RESOLVING_APPROVALS,
        sessionAttachments: sid
          ? (s.attachmentsBySession[sid] ?? EMPTY_ATTACHMENTS)
          : EMPTY_ATTACHMENTS,
        streaming: sid ? s.streamingBySession[sid] : undefined,
        pendingInputs: sid
          ? (s.pendingInputsBySession[sid] ?? EMPTY_PENDING_INPUTS)
          : EMPTY_PENDING_INPUTS,
        presets: s.presets,
        selectedPresetId: sessionPreset(s),
        permissionPreset: s.permissionPreset,
        setSelectedPresetId: s.setSelectedPresetId,
      };
    }),
  );

  const {
    text: draft, staged: stagedAttachments, uploading, sending, error: uploadErr, revision:editorRevision,
    setDraft, attachFiles, removeAttachment, send, uploadStaged,
    editCopy, cancelCopy, takeDraft, restoreDraft, original, pending, failed, missing, retryAttachment, saveSelection, edit: draftEdit,
  } = useComposerDraft(activeSessionId, routes, locale, localSession?.id);
  const selectedPresetId = localSession ? localSession.preset : recordedPreset;
  const recordedAvailability = activeSummary?.agent_preset === selectedPresetId
    ? activeSummary.agent_preset_available : undefined;
  const unavailablePreset = !!selectedPresetId && !(recordedAvailability ?? presets.some(
    p => p.id === selectedPresetId || p.name === selectedPresetId,
  ));

  const isStreaming = Boolean(streaming?.active);
  const resolvingIds = useMemo(
    () => new Set(Object.keys(resolvingApprovals)),
    [resolvingApprovals],
  );
  const lastEventSeq = events.length > 0 ? events[events.length - 1].seq : -1;
  const askUserUi = useAskUserUiState(activeSessionId, approvals, resolvingIds, events.length, locale, onResolveApproval, {
    lastSeq: lastEventSeq,
    snapshotEventCount: snapshot?.event_count,
    lastTurnEndReason: snapshot?.last_turn_end_reason,
    pendingHitlCalls: snapshot?.pending_hitl_calls,
    isZeroBased: isZeroBasedHistory(events, hasMoreEvents),
  });
  const effectiveApprovals = askUserUi.visibleApprovals;
  const unresolvedHitlCalls = useMemo(
    () => (snapshot?.pending_hitl_calls ?? []).filter((cid) => !resolvingIds.has(cid)),
    [resolvingIds, snapshot?.pending_hitl_calls],
  );
  const hasResolvingApprovals = resolvingIds.size > 0;
  const turnPendingInputs = useMemo(
    () => pendingInputs.filter((p) => p.placement === 'turn' && !p.deferred),
    [pendingInputs],
  );
  const steeringPendingInputs = useMemo(
    () => pendingInputs.filter((p) => p.placement === 'steering' && !p.deferred),
    [pendingInputs],
  );

  const timelineAssemblerRef = useRef<IncrementalTimelineAssembler | null>(null);
  if (!timelineAssemblerRef.current) {
    timelineAssemblerRef.current = new IncrementalTimelineAssembler();
  }

  const timelineTurns = useMemo(
    () =>
      timelineAssemblerRef.current!.assemble(
        activeSessionId ?? '__none__',
        events,
        streaming,
        snapshot,
        turnPendingInputs,
        resolvingApprovals,
      ),
    [activeSessionId, events, resolvingApprovals, snapshot, streaming, turnPendingInputs],
  );
  const displayProjection = useMemo(
    () => projectDisplayTimelineTurns(
      timelineTurns, snapshot, events, hasMoreEvents,
      isStreaming || hasResolvingApprovals || effectiveApprovals.length > 0,
    ),
    [effectiveApprovals.length, events, hasMoreEvents, hasResolvingApprovals, isStreaming, snapshot, timelineTurns],
  );

  const toolReviews = useVisibleReviews(reviewInbox, activeSessionId, timelineTurns, routes);
  const attachmentMetaById = useMemo(() => {
    const map = new Map<string, AttachmentMetaDto>();
    for (const att of sessionAttachments) {
      map.set(att.id, att);
    }
    return map;
  }, [sessionAttachments]);

  const lastTurn = timelineTurns[timelineTurns.length - 1];
  const {bindings, reviews} = useMemo(() => reviewHistory(events), [events]);
  const operationFor = (turn: typeof lastTurn) => bindings.get(turn.turn) ?? turn.userMessages[0]?.operationId;
  const currentTurn = Math.max(snapshot?.current_turn ?? 0, lastTurn?.turn ?? 0);
  const review = reviews.get(currentTurn);
  const operationId = bindings.get(currentTurn) ??
    (lastTurn?.turn === currentTurn ? lastTurn.userMessages[0]?.operationId : undefined);
  // Ending supervision commits a successor receipt without adding a new turn.
  // The original snapshot still says awaiting_human after a reload.
  const reviewKey = JSON.stringify([activeSessionId, currentTurn, operationId]);
  const [settled, setSettled] = useState<{ key: string; status: 'completed' | 'cancelled' }>();
  const settledStatus = settled?.key === reviewKey ? settled.status : undefined;
  useEffect(() => { setSettled(undefined); }, [reviewKey]);
  const checking = review?.phase === 'checking' && lastTurn?.status === 'running';
  const awaitingHuman =
    effectiveApprovals.length > 0 ||
    unresolvedHitlCalls.length > 0 ||
    (!settledStatus && !checking && !hasResolvingApprovals && (lastTurn?.status === 'awaiting_human' ||
      (snapshot?.current_turn === currentTurn && snapshot.last_turn_end_reason === 'awaiting_human')));
  const isTurnActivelyRunning =
    !awaitingHuman &&
    (isStreaming ||
      hasResolvingApprovals ||
      lastTurn?.status === 'running' ||
      turnPendingInputs.length > 0);
  const runningPhase: 'working' | 'thinking' =
    streaming?.active && streaming.thinking.trim().length > 0 && !streaming.text
      ? 'thinking'
      : 'working';
  const runningStartedAtMs = streaming?.startedAtMs ?? lastTurn?.startedAtMs;

  const streamingToolChars = streaming?.toolCallDeltas
    ? Object.values(streaming.toolCallDeltas).reduce((sum, v) => sum + v.length, 0)
    : 0;
  const [remoteUpdates,setRemoteUpdates] = useState(0);
  const onRemoteReply = useCallback(() => setRemoteUpdates(n => n + 1), []);
  const contentSignal =
    remoteUpdates +
    events.length * 1_000_000 +
    (streaming?.text.length ?? 0) +
    (streaming?.thinking.length ?? 0) +
    streamingToolChars +
    pendingInputs.length * 100 +
    effectiveApprovals.length * 50 +
    resolvingIds.size * 25;

  const {
    scrollContainerRef,
    isFollowing,
    showScrollBottom,
    activeTurn,
    scrollToBottom,
    scrollToTurn,
    preparePrependAnchor,
  } = useChatScroll({
    sessionId: activeSessionId,
    turnCount: timelineTurns.length + pendingInputs.filter(item => item.deferred).length,
    contentSignal,
    isStreaming: isTurnActivelyRunning,
    oldestEventSeq,
  });

  const onLoadOlderEvents = useCallback(() => {
    void handleLoadOlderEvents(activeSessionId ?? undefined, preparePrependAnchor);
  }, [activeSessionId, handleLoadOlderEvents, preparePrependAnchor]);

  const {lineageOpen,lineage,setLineageOpen,toggleLineage} = useLineage(activeSessionId,routes);
  const isWelcomeEmpty =
    timelineTurns.length === 0 &&
    !streaming?.active &&
    pendingInputs.length === 0 &&
    !awaitingHuman &&
    !hasResolvingApprovals &&
    !hasPendingPlan &&
    !lineageOpen &&
    todoCount === 0 &&
    (snapshot?.tool_cards.length ?? 0) === 0;

  const exportPath = (format: 'md' | 'jsonl') =>
    `/sessions/${encodeURIComponent(activeSessionId ?? '')}/export?format=${format}`;
  const protectedMedia = !!media || (!!routes.fetchBlob && sdk.auth.getPrincipal()?.auth_method === 'jwt');
  const exportSession = (format:'md'|'jsonl') => {
    const path = exportPath(format);
    if (protectedMedia) void download(sdk,path,activeSessionId+'.'+format,t('timeline.downloadFailed'),media);
    else window.open(routes.url(path),'_blank','noopener,noreferrer');
  };

  // Keep disabled built-ins reserved. A removed plugin must never turn its
  // command (and any staged attachments) into a message or a steering request.
  const { modelState, checkModel } = useAgentRuntime();
  const modelReady = modelState===undefined || modelState==='ready';
  const blocked = awaitingHuman || hasPendingPlan || hasResolvingApprovals;
  const [cleared, setCleared] = useState<{scope:string; text:string}>();
  const scope = activeSessionId ?? localSession?.id ?? '';
  const clearText = () => {
    if (draft && draft.trim().toLowerCase() !== '/clear') setCleared({scope,text:draft});
    setDraft('');
  };
  const slashCommands = new Map<string, (() => void) | undefined>([
    ['/compact', modelReady && activeSessionId && !blocked && !isTurnActivelyRunning ? () => { void onSend('/compact'); } : undefined],
    ['/plan', !blocked && (activeSessionId || localSession) && onChangeExecutionMode ? () => onChangeExecutionMode('plan') : undefined],
    ['/execute', !blocked && (activeSessionId || localSession) && onChangeExecutionMode ? () => onChangeExecutionMode('execute') : undefined],
    ['/fork', activeSessionId && !blocked ? () => onFork() : undefined],
    ['/reload', workspace && !blocked ? onReloadWorkspace : undefined],
    ['/export-md', activeSessionId ? () => exportSession('md') : undefined],
    ['/export-jsonl', activeSessionId ? () => exportSession('jsonl') : undefined],
    ['/clear', draft ? clearText : undefined],
  ]);
  const text = draft.trim();
  const key = text.startsWith('/') ? text.toLowerCase() : '';
  const steer = !blocked && isTurnActivelyRunning && (checking || !stagedAttachments.length);
  const ready = activeSessionId || (!workspace?.draft && !localSession) || (workspace?.draft && localSession?.selection?.folders.length &&
    localSession.selection.folders.every(f=>!f.mode || !!f.branch?.trim()));
  const canSubmit = !blocked && !!ready && !sending && !uploading && !missing.length && !failed.length && (!!text || !!stagedAttachments.length)
    && !(checking && stagedAttachments.length)
    && (slashCommands.has(key) ? !!slashCommands.get(key) : modelReady && (steer || !unavailablePreset));
  const connected = useSessionStore(state=>state.wsConnected);
  const queue = useApprovalQueue({
    connected,
    sdk, session:activeSessionId, created:activeSummary?.created_at_ms, turn:currentTurn, preset:selectedPresetId,
    turnState:lastTurn?.turn===currentTurn ? lastTurn.status : 'unknown',
    approvals, pending:unresolvedHitlCalls, resolving:hasResolvingApprovals, plan:planGate,
    checkModel, modelReady, canQueue:modelReady && !sending && !uploading && !missing.length && !failed.length && !original &&
      !unavailablePreset && (!!text || !!stagedAttachments.length) && !stagedAttachments.some(a=>a.id.startsWith('local-')),
    draft:{text:draft,staged:stagedAttachments}, take:takeDraft, restore:restoreDraft, ready:editorRevision>0,
    attachments:sessionAttachments, locale,
  });
  const submit = () => {
    if (!canSubmit) return;
    if (slashCommands.has(key)) {
      slashCommands.get(key)?.();
      if (key !== '/clear') setDraft('');
      return;
    }
    void send(async () => checkModel && !await checkModel() ? false : steer ? (checking ? onSteer(text, currentTurn) : onSteer(text)) : stagedAttachments.length
      ? stagedAttachments.some(a=>a.id.startsWith('local-'))
        ? onSend(text, stagedAttachments.map(a => a.id), uploadStaged)
        : onSend(text, stagedAttachments.map(a => a.id))
      : onSend(text), () => scrollToBottom('smooth'));
  };

  // A session created before the workspace provider mounted follows the current
  // workspace. A pinned session may only resolve its own root or binding.
  const binding = activeSummary?.workspace_binding;
  const starterWorkspace = !isWelcomeEmpty ? null : activeSessionId
    ? binding ? workspace?.restoreDraft?.(binding) ?? binding
      : activeSummary && workspace?.draft?.(activeSummary.workspace_root ?? undefined)
    : localSession?.selection;
  const handleStarterSelect = (prompt: string): void => {
    setDraft(prompt);
    textareaRef.current?.focus();
  };

  const retries=useRetryTurn(sdk,activeSessionId,activeSummary?.created_at_ms,currentTurn,selectedPresetId,
    blocked || !modelReady || isTurnActivelyRunning || unavailablePreset,locale,checkModel);

  const handleEditPrompt = (prompt: string, ids?: readonly string[]): void => {
    editCopy(prompt,ids);
    textareaRef.current?.focus();
  };

  const turnForkBoundarySeq = (turn: TimelineTurn): number => {
    let maxSeq = turn.anchorSeq;
    for (const msg of turn.userMessages) {
      if (msg.seq > maxSeq) maxSeq = msg.seq;
    }
    for (const item of turn.items) {
      if ('seq' in item && typeof item.seq === 'number' && item.seq > maxSeq) {
        maxSeq = item.seq;
      }
    }
    return maxSeq;
  };

  const sessions = useSessionStore(s => s.sessions);
  const summaries = useSessionStore(s => s.sessionSummaries);
  const sessionName = useMemo(() => sessionNames(sessions,summaries,locale),[sessions,summaries,locale]);
  const sessionChipLabel = sessionName(activeSessionId);

  const hasHitlGate =
    effectiveApprovals.length > 0 || (awaitingHuman && Boolean(activeSessionId)) || hasPendingPlan;

  const needsReview = awaitingHuman && effectiveApprovals.length === 0 && !hasPendingPlan;
  const composerDock = (
    <ComposerDock
      key={activeSessionId ?? localSession?.id}
      canSubmit={canSubmit}
      steer={steer}
      reviewing={checking}
      awaitingApproval={blocked}
      unavailablePreset={unavailablePreset}
      activeSessionId={activeSessionId}
      draft={draft}
      onDraftChange={setDraft}
      editCopy={original ? cancelCopy : undefined}
      fileState={{pending, failed, missing, retryAttachment}}
      draftEdit={draftEdit}
      onSelection={saveSelection}
      sending={sending}
      isStreaming={isTurnActivelyRunning}
      isWelcomeEmpty={isWelcomeEmpty}
      executionMode={executionMode}
      permissionPreset={permissionPreset}
      presets={presets}
      selectedPresetId={selectedPresetId}
      onSelectPreset={localSession ? preset => editDraft?.({ preset }) : setSelectedPresetId}
      onOpenPermissionsSettings={onOpenPermissionsSettings}
      onChangeExecutionMode={onChangeExecutionMode}
      onOpenModelsSettings={onOpenModelsSettings}
      stagedAttachments={stagedAttachments}
      uploading={uploading || sending}
      uploadErr={uploadErr}
      onAttachFiles={attachFiles}
      onRemoveAttachment={removeAttachment}
      snapshot={snapshot}
      slashCommands={slashCommands}
      onSubmit={submit}
      onCancel={() => checking ? onCancel(currentTurn) : onCancel()}
      textareaRef={textareaRef}
    />
  );

  const composerElement = (
    <SlotHost
      name="conversation.composer"
      props={{ sessionId: activeSessionId, isStreaming: isTurnActivelyRunning }}
    >
      <div className={`composer-takeover-stack ${isWelcomeEmpty ? 'centered' : ''}`}>
        {askUserUi.receiptNotices.map((notice) => (
          <div key={`${notice.callId}:${notice.createdAtMs}`} className="hitl-feedback-row hitl-receipt-notice" data-testid="hitl-question-receipt">
            <p className="hitl-feedback info" role="status">{notice.text}</p>
            <button type="button" className="btn ghost sm" onClick={() => askUserUi.dismissReceiptNotice(notice)}>
              {translateLocal('chat.dismissNotice', locale, t)}
            </button>
          </div>
        ))}
        {needsReview && activeSessionId && !unresolvedHitlCalls.length && operationId && !lastTurn?.uncertainTool ? (
          <SupervisionPanel
            key={reviewKey}
            routes={routes}
            sessionId={activeSessionId}
            operationId={operationId}
            review={review}
            onSettled={status => setSettled({ key: reviewKey, status })}
            onReload={onSelectSession}
            onOpenModelsSettings={onOpenModelsSettings}
          />
        ) : hasHitlGate ? (
          <ComposerGate key={`gate:${activeSessionId}`}>
            {effectiveApprovals.map((ap) => {
              const isAsk = ap.kind === 'ask_user';
              return (
                <ApprovalCard
                  key={`${activeSessionId ?? ap.session_id}:${ap.call_id}:${ap.created_at_ms}`}
                  approval={ap}
                  drafts={sdk.drafts}
                  busy={Boolean(resolvingApprovals[ap.call_id]) || (isAsk && askUserUi.isBusy(ap))}
                  draft={isAsk ? askUserUi.draftFor(ap) : undefined}
                  onDraftChange={isAsk ? (v) => askUserUi.setDraftFor(ap, v) : undefined}
                  feedback={isAsk ? askUserUi.feedbackFor(ap) : undefined}
                  onFeedbackChange={isAsk ? (next) => askUserUi.setFeedbackFor(ap, next) : undefined}
                  onDismiss={isAsk && askUserUi.canDismiss(ap) ? () => askUserUi.dismiss(ap) : undefined}
                  onResolve={async (_callId, decision, text) => {
                    const result = await askUserUi.resolveApproval(ap, decision, text);
                    queue.decided(ap, decision, result);
                    return result;
                  }}
                />
              );
            })}

            {needsReview && activeSessionId && (
              unresolvedHitlCalls.length > 0 ? (
                <div className="hitl-banner" role="alert" data-testid="hitl-fallback-banner">
                  <div className="hitl-title-group">
                    <AlertTriangle size={15} style={{ color: 'var(--warning-text)' }} />
                    <strong>{t('hitl.fallbackTitle', { calls: unresolvedHitlCalls.join(', ') })}</strong>
                    <button className="btn sm" type="button" onClick={() => onSelectSession?.(activeSessionId)}>
                      {t('hitl.reload')}
                    </button>
                  </div>
                </div>
              ) : (
                <div className="hitl-actions">
                  <span role="status">{t('supervision.unknown')}</span>
                  <button
                    type="button"
                    className="btn sm"
                    disabled={loadingOlderEvents}
                    onClick={hasMoreEvents ? onLoadOlderEvents : () => onSelectSession?.(activeSessionId)}
                  >
                    {t('supervision.inspect')}
                  </button>
                </div>
              )
            )}

            {hasPendingPlan && (
              <PlanReviewCard key={activeSessionId} onApprovePlan={onApprovePlan} />
            )}
          </ComposerGate>
        ) : null}
        {cleared?.scope === scope && !draft && (
          <div className="hitl-actions" role="status">
            {translateLocal('composer.cleared', locale, t)}
            <button type="button" className="btn sm" onClick={() => {
              setDraft(cleared.text);
              setCleared(undefined);
              textareaRef.current?.focus();
            }}>{translateLocal('composer.undo', locale, t)}</button>
          </div>
        )}
        {retries.notice}
        {queue.notice}
        <ModelNotice key={'model-'+scope} draft={draft} configure={onOpenModelsSettings}/>
        {composerDock}
      </div>
    </SlotHost>
  );

  return (
    <div className="chat-workbench">
      <header className="chat-topbar">
        <div className="chat-topbar-left">
          {!sidebarOpen && onToggleSidebar && (
            <button
              type="button"
              className="btn ghost icon-only"
              onClick={onToggleSidebar}
              aria-label={t('shell.openSidebar')}
              title={t('shell.openSidebar')}
            >
              <PanelLeft size={16} />
            </button>
          )}
          <span className="session-title-chip" data-session-id={activeSessionId} title={sessionChipLabel}>
            {sessionChipLabel}
          </span>
        </div>

        <div className="chat-topbar-right">
          {activeSessionId && <ActionPopover key={activeSessionId} label={t('session.actions')}>
            {close => <>
              <button type="button" onClick={() => { close(); onFork(); }}>
                <GitFork size={14} />{t('timeline.forkTurn')}
              </button>
              <button type="button" onClick={() => { close(); void toggleLineage(); }}>
                <GitBranch size={14} />{t('timeline.lineage')}
              </button>
              <CopySessionId id={activeSessionId} copyId={media ? () => media.copyText(activeSessionId) : undefined}/>
              {(['md', 'jsonl'] as const).map(format => {
                const label = <><Download size={14} />{t(format === 'md' ? 'timeline.exportMd' : 'timeline.exportJsonl')}</>;
                return protectedMedia ? <button key={format} type="button" data-testid={'export-'+format}
                  onClick={() => { close(); exportSession(format); }}>{label}</button>
                  : <a key={format} href={routes.url(exportPath(format))} target="_blank" rel="noreferrer" onClick={close}>{label}</a>;
              })}
            </>}
          </ActionPopover>}

          {onOpenCommandPalette && (
            <button
              type="button"
              className="btn ghost icon-only"
              onClick={onOpenCommandPalette}
              aria-label={t('shell.commandPalette')}
              title={`${t('shell.commandPalette')} (Cmd/Ctrl+K)`}
            >
              <Command size={14} />
            </button>
          )}

          {onToggleBottom && (
            <button type="button" className="btn ghost icon-only" onClick={onToggleBottom}
              aria-label={t('shell.toggleBottom')} title={t('shell.toggleBottom')} data-testid="toggle-bottom-btn">
              <PanelBottom size={15} />
            </button>
          )}
          {onToggleRightbar && (
            <button
              type="button"
              className={`btn ghost icon-only ${rightbarOpen ? 'active-chrome' : ''}`}
              onClick={onToggleRightbar}
              aria-pressed={rightbarOpen}
              aria-label={t('shell.openRightSidebar')}
              title={`${t('shell.openRightSidebar')} (Cmd/Ctrl+Alt+B)`}
              data-testid="toggle-rightbar-btn"
            >
              <PanelRight size={15} />
            </button>
          )}
        </div>
        {/* The host header is pinned to the outer edge even if a release
            changes the order of the session's own controls. */}
        <SlotHost name="header.actions" props={{}} />
        {notificationButton}
      </header>
      {restoreIssue && <div className="host-banner-strip" role="alert">
        <span>{translateLocal(
          restoreIssue === 'draft' ? 'composer.draftIndexFailed' :
            restoreIssue === 'creation' ? 'timeline.restoreCreationUnconfirmed' : 'timeline.restorePartial',
          locale,
          t,
        )}</span>
        <button type="button" className="btn sm" onClick={retryRestore}>{t('auth.retry')}</button>
      </div>}

      {/* Keep the composer mounted while history replaces the welcome screen.
          Changing the session still resets the keyed editor and its controls. */}
      <div className={isWelcomeEmpty ? 'welcome-stage' : undefined}
        style={isWelcomeEmpty ? undefined : { display: 'contents' }}>
        <div className={isWelcomeEmpty ? 'welcome-inner' : 'chat-active-shell'}>
          {isWelcomeEmpty ? <>
            <h1 className="welcome-heading">{t('timeline.welcomeHeading')}</h1>
            <p className="welcome-subtitle">{t(workspace ? 'timeline.welcomeSubtitle' : 'timeline.welcomeWithoutWorkspace')}</p>
          </> : (
            <div className="chat-scroll-stage">
              <div
                ref={scrollContainerRef}
                className="chat-scroll-pane"
                data-following={isFollowing ? 'true' : undefined}
              >
                <div className="chat-column">
                  {lineageOpen && (
                    <ChatStatusCards
                      lineageOpen={lineageOpen}
                      lineage={lineage}
                      onCloseLineage={() => setLineageOpen(false)}
                      onSelectSession={onSelectSession}
                    />
                  )}

                  <TimelineHistoryLoader
                    hasMore={hasMoreEvents}
                    loading={loadingOlderEvents}
                    onLoadOlder={onLoadOlderEvents}
                  />

                  <div
                    key={activeSessionId ?? 'no-session'}
                    className="timeline-list"
                    data-testid="agent-timeline"
                  >
                    {timelineTurns.map((turn, idx) => {
                      const displayTurn = displayProjection.viewTurns[idx] ?? turn;
                      const boundId = operationFor(turn);
                      return <TimelineTurnView
                        key={`turn-${turn.turn}`}
                        turn={displayTurn}
                        reviewTarget={toolReviews.target?.turn === turn.turn ? toolReviews.target : undefined}
                        reviewPending={turn.uncertainTool ? toolReviews.reviewPending(turn) : undefined}
                        toolReview={turn.uncertainTool && activeSessionId
                          ? turn.reviewOperationIds?.map(id => <ToolReview key={id} routes={routes}
                              receipt={toolReviews.receipt(id)} onReceipt={toolReviews.receive}
                              sessionId={activeSessionId} operationId={id} />)
                          : undefined}
                        progress={activeSessionId && turn === lastTurn && !turn.uncertainTool
                          ? <TurnProgress events={events} turn={turn.turn} status={turn.status}
                              sessionId={activeSessionId} operationId={boundId} routes={routes} navigate={view => sdk.ui.navigate(view)} />
                          : undefined}
                        isLatestTurn={idx === timelineTurns.length - 1}
                        attachmentMetaById={attachmentMetaById}
                        onOpenFile={onOpenFile}
                        onOpenChanges={onOpenChanges}
                        onFork={() => onFork(turnForkBoundarySeq(turn))}
                        onRetry={turn.uncertainTool || (turn.status === 'failed' && boundId)
                          ? undefined : retries.retry}
                        onRewrite={turn.uncertainTool ? undefined : retries.rewrite}
                        onOpenModelsSettings={onOpenModelsSettings}
                        onEditPrompt={original || uploading || sending ? undefined : handleEditPrompt}
                      />;
                    })}
                    {review && (checking || review.phase === 'guided') && <ReviewProgress review={review} />}
                    {settledStatus && !hasHitlGate && <div role="status" className="turn-terminal-notice">
                      {t('supervision.' + settledStatus)}
                    </div>}
                  </div>

                  {activeSessionId && pendingInputs.filter(item => item.deferred).map(input =>
                    <DeliveryNotice key={JSON.stringify([activeSessionId,input.id])} input={input} sid={activeSessionId}
                      routes={routes} onReply={onRemoteReply}
                      restore={text => setDraft(draft ? draft + '\n' + text : text)} />)}
                  <RunningStatus
                    active={isTurnActivelyRunning}
                    startedAtMs={runningStartedAtMs}
                    phase={runningPhase}
                  />

                  {steeringPendingInputs.map((item) => (
                    <div
                      key={item.id}
                      className="user-turn-row steering pending"
                      data-testid={`pending-steer-${item.id}`}
                    >
                      <UserAttachments
                        imageIds={item.attachmentIds}
                        attachmentMetaById={attachmentMetaById}
                      />
                      <article className="message-card user">
                        <MarkdownBody text={item.text} onOpenFile={onOpenFile} />
                      </article>
                      <span className="pending-input-hint">{t(review && awaitingHuman
                        ? 'supervision.queued' : checking ? 'supervision.pending' : 'timeline.sending')}</span>
                    </div>
                  ))}
                </div>
              </div>

              <TurnNavigator
                turns={displayProjection.navigatorTurns}
                activeTurn={activeTurn}
                onJumpToTurn={scrollToTurn}
              />

              {showScrollBottom && (
                <button
                  type="button"
                  className="scroll-bottom-btn"
                  onClick={() => scrollToBottom('smooth')}
                  aria-label={t('timeline.scrollToBottom')}
                >
                  <ArrowDown size={14} />
                  <span>{t('timeline.scrollToBottom')}</span>
                </button>
              )}
            </div>
          )}
          {storageWarning}
          {waitingForSession ? !restoreIssue && (
            <p className="welcome-subtitle" role="status">{t('timeline.loadingSession')}</p>
          ) : composerElement}
          {isWelcomeEmpty && !waitingForSession && !blocked && !draft && !stagedAttachments.length &&
            !unavailablePreset && modelState === 'ready' && permissionPreset && workspace && starterWorkspace &&
            <StarterActions key={JSON.stringify([scope, permissionPreset])} sdk={sdk} locale={locale}
              workspace={starterWorkspace} session={activeSessionId} preset={selectedPresetId ?? null} onChoose={handleStarterSelect} />}
        </div>
      </div>
    </div>
  );
}
