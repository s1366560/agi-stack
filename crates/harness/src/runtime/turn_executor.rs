//! Single-turn execution setup, compaction recovery, static prompt seeding,
//! and flush + checkpoint persistence on `HarnessRuntime`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agistack_core::agent::budget::CostBudget;
use agistack_core::agent::compaction::CompactionSummarizerPort;
use agistack_core::agent::compaction_seam::{
    CompactionLoopHook, CompactionSeam, ExtractiveCompactionSummarizer, PrefixReusingLlmSummarizer,
    SyncedSessionJournal,
};
use agistack_core::agent::loop_driver::{
    AgentLoopDriver, LoopCancellation, LoopTurnResult, ToolStepProvider, TurnRunOptions,
    WebFetchBudget,
};
use agistack_core::agent::projections::enqueue_session_input;
use agistack_core::agent::session::{
    EpochHeader, InboxTarget, MessageSource, QueuedInput, SessionEventPayload,
    SessionPersistencePort, TurnEndReason,
};
use agistack_core::ports::{CoreError, CoreResult};
use uuid::Uuid;

use crate::attachments::LocalImageOffloadAuthority;
use crate::composite_tools::CompositeToolHost;
use crate::event_bridge::session_tool_principal;
use crate::preset::AgentPreset;
use crate::runtime::actor_registry::{ActiveSpawnPolicy, SessionSlot};
use crate::runtime::dispatch::TurnDispatchError;
use crate::runtime::durable_inbox::{
    PendingDurableAcks, PendingLaneMarks, PendingRequeueItems, TurnInboxRequeueGuard,
};
use crate::runtime::step_hooks::{
    BroadcastLoopHook, DynamicCompositeToolHost, DynamicEventBusToolStepProvider, PreStepContext,
};
use crate::runtime::subagent_storage::WeakHarnessSubagentRunner;
use crate::runtime::HarnessRuntime;
use crate::runtime_types::SystemClock;
use crate::session_ops::normalize_tenant_id;
use crate::subagent_tools::{CoordinationTools, SubagentRunnerPort};
use agistack_workspace_policy::workspace_snapshot_digest;

mod init;
mod summary;
use init::FirstSurfaceInit;
use summary::TurnSummarizer;

pub(crate) struct TurnInput<'a> {
    pub session_id: &'a str,
    pub expected_tenant: Option<&'a str>,
    pub prompt: &'a str,
    pub operation: Option<super::InputFence<'a>>,
    pub resume: Option<super::ResumeCheckpoint<'a>>,
    pub enqueue_user_prompt: bool,
    pub preset_id: Option<&'a str>,
    pub attachment_ids: &'a [String],
    pub depth: u32,
    pub source: MessageSource,
    pub allowed_tools_override: Option<Vec<String>>,
    pub system_prompt_override: Option<String>,
    pub max_steps_override: Option<u32>,
    pub parked_ask_user: Option<(u32, &'a str)>,
}

pub(crate) struct FlushBroadcast<'a> {
    pub session_id: &'a str,
    pub already_persisted: usize,
    pub already_broadcasted: usize,
    pub expected_tenant: Option<&'a str>,
    pub broadcast_tenant: Option<&'a str>,
    pub persistence: Option<&'a dyn SessionPersistencePort>,
}

impl HarnessRuntime {
    pub(super) async fn run_locked_turn(
        &self,
        req: TurnInput<'_>,
        slot: &SessionSlot,
        cancel: &LoopCancellation,
    ) -> Result<(CoreResult<LoopTurnResult>, bool), TurnDispatchError> {
        let rejection = req.admission_failure_class();
        let TurnInput {
            session_id,
            expected_tenant,
            prompt,
            mut operation,
            resume,
            enqueue_user_prompt,
            preset_id,
            attachment_ids,
            depth,
            source,
            allowed_tools_override,
            system_prompt_override,
            max_steps_override,
            parked_ask_user,
        } = req;
        // A saved, read-only preset must never fall back to the default tool grant.
        if matches!(
            preset_id.unwrap_or(&self.config.default_preset_id),
            "builtin:workspace-supervisor" | "workspace-supervisor"
        ) {
            return Err(TurnDispatchError(
                CoreError::Harness("Retired agent preset".into()),
                rejection,
            ));
        }
        let execution = match operation.as_mut().and_then(|f| f.admission.take()) {
            Some(ticket) => Some(ticket),
            None => self
                .reserve_plugin_input()
                .map_err(|e| TurnDispatchError(e, rejection))?,
        };
        if let Some(token) = &execution {
            let stopped = cancel.clone();
            token.0.on_revoke(move || stopped.cancel());
        }
        let header = match expected_tenant {
            Some(tenant) => Some(self.verify_session_tenant(session_id, tenant).await?),
            None => self.persistence.read_header(session_id).await?,
        };
        let verified_tenant = expected_tenant.map(normalize_tenant_id);
        let session_tenant_id = header
            .as_ref()
            .map(|h| normalize_tenant_id(&h.tenant_id))
            .unwrap_or_else(|| "default".to_string());
        let broadcast_tenant = Some(session_tenant_id.clone());
        let header_workspace_root = header.as_ref().and_then(|h| h.workspace_root.as_deref());
        let workspace_binding = header.as_ref().and_then(|h| h.workspace_binding.as_ref());
        let tool_principal = session_tool_principal(&session_tenant_id, session_id);
        let (mut turn_lease, turn_persistence) = self
            .acquire_turn_lease_and_persistence(session_id, verified_tenant.as_deref())
            .await?;
        if let Some(guard) = &turn_lease {
            guard.cancel_on_loss(cancel);
        }
        let attempt_id = operation.as_ref().and_then(|f| f.operation_attempt);
        let is_continuation =
            !enqueue_user_prompt || resume.is_some() || !matches!(source, MessageSource::User);
        self.check_monthly_token_budget_with_lease(&session_tenant_id, &mut turn_lease)
            .await
            .map_err(|error| match error {
                CoreError::TurnQuotaExceeded(message) if is_continuation => {
                    CoreError::Harness(format!("QUOTA_EXCEEDED: {message}"))
                }
                other => other,
            })?;
        let turn_quota = self
            .acquire_turn_quota_with_lease(
                &session_tenant_id,
                session_id,
                attempt_id,
                depth,
                cancel,
                &mut turn_lease,
            )
            .await
            .map_err(|error| match error {
                // An approval continuation may already have consumed the
                // pending decision or executed its approved tool.
                CoreError::TurnQuotaExceeded(message) if is_continuation => {
                    CoreError::Harness(format!("QUOTA_EXCEEDED: {message}"))
                }
                other => other,
            })?;
        let outcome: Result<_, TurnDispatchError> = super::turn_quota::run_with_turn_guards(
            turn_lease,
            turn_quota,
            crate::event_bridge::with_turn_visibility(header.as_ref(), async {
        let same_session = header.as_ref().map(|h| h.created_at_ms) == operation.as_ref().map(|f| f.session_created_at_ms);
        let selected = self.admitted_model(operation.is_some()).map_err(|e| {
            if same_session { TurnDispatchError(e, rejection) } else { e.into() }
        })?;
        let turn_spill = self.spill_for_tenant(&session_tenant_id)?;
        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let mut preset = preset_id
            .and_then(|id| self.presets().get(id))
            .or_else(|| self.presets().get(&self.config.default_preset_id))
            .cloned()
            .unwrap_or_else(AgentPreset::fallback_default);
        preset.can_spawn &= !workspace_binding.is_some_and(|b| b.is_no_workspace());
        let effective_max_spawn_depth = preset.max_spawn_depth.min(self.config.max_subagent_depth);
        if let Ok(mut policy) = slot.active_spawn_policy.lock() {
            // Publish active spawn policy BEFORE load_session (fail-closed while reading
            // persisted resume overrides so concurrent callers never observe None or widened spawn).
            *policy = Some(ActiveSpawnPolicy {
                can_spawn: preset.can_spawn && allowed_tools_override.is_none() && resume.is_none(),
                current_depth: depth,
                max_spawn_depth: effective_max_spawn_depth,
            });
        }

        let mut session = self.load_session(session_id).await?;
        let (allowed_tools_override, system_prompt_override, max_steps_override) =
            if let Some(cp) = &resume {
                if allowed_tools_override.is_none()
                    && system_prompt_override.is_none()
                    && max_steps_override.is_none()
                {
                    match cp.persisted_overrides(&session)? {
                        Some(saved) => (
                            saved.allowed_tools_override,
                            saved.system_prompt_override,
                            saved.max_steps_override,
                        ),
                        None => (None, None, None),
                    }
                } else {
                    (
                        allowed_tools_override,
                        system_prompt_override,
                        max_steps_override,
                    )
                }
            } else {
                (
                    allowed_tools_override,
                    system_prompt_override,
                    max_steps_override,
                )
            };
        let (narrowed_patterns, prompt_override) = super::turn_overrides::apply_turn_overrides(
            &mut preset,
            allowed_tools_override.as_deref(),
            system_prompt_override.as_deref(),
        );
        if let Ok(mut policy) = slot.active_spawn_policy.lock() {
            *policy = Some(ActiveSpawnPolicy {
                can_spawn: preset.can_spawn,
                current_depth: depth,
                max_spawn_depth: effective_max_spawn_depth,
            });
        }
        if let Some((expected_turn, call_id)) = parked_ask_user {
            if !same_session || !Self::can_resume_parked_ask_user(&session, expected_turn, call_id) {
                return Err(CoreError::Checkpoint("STALE_PARKED_ASK_USER".into()).into());
            }
        }
        let answer_only = operation.as_ref().is_some_and(|f| f.answer_only);
        let follow_up = operation.as_ref().and_then(|f| f.follow_up);
        if let Some(rule) = follow_up {
            if !rule.accepts(&session, now_ms)
                || !self.approvals.list_pending(session_id).is_empty()
                || !same_session
            {
                return Err(CoreError::Checkpoint("STALE_FOLLOW_UP".into()).into());
            }
            for id in attachment_ids {
                let store = self.attachments.as_ref().ok_or(CoreError::NotFound)?;
                if store
                    .read_bytes_for_tenant(&session_tenant_id, id)?
                    .is_none_or(|(meta, _)| meta.session_id != session_id)
                {
                    return Err(CoreError::Checkpoint("STALE_FOLLOW_UP".into()).into());
                }
            }
        }
        // A different host may have committed a pause between the local
        // wakeup check and acquisition of this session's write lease.
        if !enqueue_user_prompt && resume.is_none() && super::stopped_turn::retired_pause(&session) {
            return Err(CoreError::Checkpoint("STALE_OPERATION".into()).into());
        }
        let pinned = session.fold_workspace_root(header_workspace_root);
        let roots = self.resolve_turn_workspace(&session_tenant_id, pinned, workspace_binding).await?;
        let effective_workspace_root = roots.first().map(|p| p.to_string_lossy().into_owned());
        let workspace_snapshot = if workspace_binding.is_some() {
            Some(format!("bound:{}", workspace_snapshot_digest(&roots)?))
        } else if pinned.is_none() && !roots.is_empty() {
            Some(workspace_snapshot_digest(&roots)?)
        } else {
            None
        };
        let mut max_steps = max_steps_override.filter(|&m| m>0)
            .map_or(preset.max_iterations, |m| preset.max_iterations.min(m))
            .min(self.config.max_steps_per_turn);
        let identity = operation.as_ref().map(|f| f.message_id);
        let operation_attempt = operation.as_ref().and_then(|f| f.operation_attempt);
        let tool_free_override =
            allowed_tools_override.is_some() && narrowed_patterns.is_empty();
        let policy_digest = if identity.is_some() {
            let data = match (&prompt_override, tool_free_override) {
                (Some(p), true) => {
                    serde_json::to_string(&(&roots, workspace_binding, &preset, p, true))
                }
                (Some(p), false) => {
                    serde_json::to_string(&(&roots, workspace_binding, &preset, p))
                }
                (None, true) => serde_json::to_string(&(&roots, workspace_binding, &preset, true)),
                (None, false) => serde_json::to_string(&(&roots, workspace_binding, &preset)),
            }
            .map_err(|_| CoreError::Storage("invalid checkpoint policy".into()))?;
            agistack_core::tool_permission::permission_input_digest(&data)?
        } else {String::new()};
        if let Some(cp) = &resume {
            let current = self.verify_session_tenant(session_id, &session_tenant_id).await?;
            max_steps = max_steps.min(cp.remaining_steps(&session, &policy_digest, &current, operation.as_ref(), cancel)?);
        }
        let user_blocks = enqueue_user_prompt
            .then(|| {
                self.build_user_content_blocks(
                    &session_tenant_id,
                    session_id,
                    prompt,
                    attachment_ids,
                )
            })
            .transpose()?;
        let clear_pending = resume.is_none() && !matches!(&source,
            MessageSource::Injected { producer, .. } if producer.starts_with("hitl_resolution|"));
        self.fs_observations.set_session_tenant(session_id, &session_tenant_id);
        self.fs_observations.set_session_superadmin(session_id, tool_principal.is_platform_superadmin());
        self.fs_observations.set_session_workspaces(session_id, roots.clone());
        if let Some(cp)=&resume {
            self.fs_observations.verify_checkpoint(&session,cp.turn).await?;
        }

        self.close_stale_compaction_if_open(&mut session, turn_persistence.as_ref(), session_id, now_ms).await;

        let mut persisted_len = session.event_count();

        if session.surface().nodes().is_empty() {
            self.initialize_first_surface_turn(
                &mut session,
                FirstSurfaceInit {
                    session_id,
                    verified_tenant: verified_tenant.as_deref(),
                    tool_principal: &tool_principal,
                    preset: &preset,
                    prompt,
                    source: &source,
                    header_workspace_root,
                    now_ms,
                },
            )
            .await?;
        }

        let pending_durable_acks = Arc::new(PendingDurableAcks::new());
        let pending_lane_marks = Arc::new(PendingLaneMarks::new());
        let pending_requeue = Arc::new(PendingRequeueItems::new());
        let mut requeue_guard =
            TurnInboxRequeueGuard::new(Arc::clone(&slot.inbox), Arc::clone(&pending_requeue));
        let mut pre_iter = slot.inbox.drain_all_for_tenant(broadcast_tenant.as_deref()).into_iter();
        while let Some(item) = pre_iter.next() {
            let cloned = item.clone();
            if let Err(err) = enqueue_session_input(&mut session, item.target, item.input, now_ms) {
                pending_requeue.record(usize::MAX, cloned);
                for rem in pre_iter.by_ref() {
                    pending_requeue.record(usize::MAX, rem);
                }
                Err(err)?;
            } else {
                let threshold = session.event_count();
                pending_lane_marks.record(threshold, item.target, item.seq);
                if let Some(key) = item.durable_key {
                    pending_durable_acks.record(threshold, key);
                }
                pending_requeue.record(threshold, cloned);
            }
        }

        if let Some(user_blocks) = user_blocks {
            super::stopped_turn::discard_steering(&mut session, now_ms)?;
            slot.inbox.live.open(operation.as_ref(), cancel);
            enqueue_session_input(
                &mut session,
                InboxTarget::NextTurn,
                QueuedInput {
                    message_id: operation.map_or_else(
                        || format!("msg-{}", Uuid::new_v4()),
                        |f| f.message_id.to_owned(),
                    ),
                    content: user_blocks,
                    source,
                },
                now_ms,
            )?;
        }

        let turn = session
            .iter_events()
            .filter_map(|e| match e.payload {
                SessionEventPayload::TurnStart { turn } => Some(turn),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1;

        slot.active_turn_number.store(turn, Ordering::SeqCst);
        let spawner: Option<Arc<dyn SubagentRunnerPort>> = if self.event_bus.is_some() {
            None
        } else {
            self.self_weak
                .read()
                .ok()
                .filter(|w| w.strong_count() > 0)
                .map(|w| {
                    Arc::new(WeakHarnessSubagentRunner {
                        runtime: w.clone(),
                        expected_tenant: verified_tenant.clone(),
                    }) as Arc<dyn SubagentRunnerPort>
                })
        };

        let board_source = match header.as_ref().and_then(|h| h.parent_session_id.as_deref()) {
            Some(parent_id) if depth > 0 => self.load_session(parent_id).await.ok(),
            _ => None,
        };
        let coordination = Arc::new(CoordinationTools::new(
            session_id,
            board_source.as_ref().unwrap_or(&session),
            preset.can_spawn,
            depth,
            effective_max_spawn_depth,
            spawner,
        ));

        let allowed_patterns =
            (!answer_only && (allowed_tools_override.is_none() || !narrowed_patterns.is_empty()))
                .then_some(narrowed_patterns);
        let retrieval = Arc::new(WebFetchBudget::new(Arc::new(SystemClock)));
        let nested_pipeline = Arc::new(retrieval.guard_pipeline(&self.pipeline));
        let initial_composite = Arc::new(
            CompositeToolHost::new(session_id, session.clone(), Arc::clone(&nested_pipeline))
                .with_turn_tools(allowed_patterns.clone()),
        );
        let journal = SyncedSessionJournal::new(Arc::clone(&turn_persistence), persisted_len);
        requeue_guard.attach_journal(journal.clone());
        let upgrade = super::upgrade::TurnUpgrade {
            execution, cancel: cancel.clone(), journal: journal.clone(), header: header.clone(),
            roots, harness:self.self_weak.read().map(|h|h.clone()).unwrap_or_default(),
        };
        let host_slot = Arc::new(DynamicCompositeToolHost::new(initial_composite, None, upgrade));
        let workspace_binding_arc = workspace_binding.cloned().map(Arc::new);
        let pre_step_ctx = PreStepContext {
            workspace_root: effective_workspace_root.clone(),
            workspace_snapshot: workspace_snapshot.clone(),
            workspace_binding: workspace_binding_arc.clone(),
            preset_id: preset.id.clone(),
            allowed_skills: preset.allowed_skills.clone(),
            excluded_skills: preset.excluded_skills.clone(),
        };
        let tool_step_provider = DynamicEventBusToolStepProvider {
            session_id: session_id.to_string(),
            session_tenant_id: session_tenant_id.clone(),
            tool_principal: tool_principal.clone(),
            effective_workspace_root,
            workspace_snapshot,
            workspace_binding: workspace_binding_arc,
            can_spawn_subagents: preset.can_spawn && depth < effective_max_spawn_depth,
            allowed_patterns,
            attachments: self.attachments.clone(),
            concurrency_safe_tools: self.config.concurrency_safe_tools.clone(),
            event_bus: self.event_bus.clone(),
            persistence: Arc::clone(&self.persistence),
            pipeline: nested_pipeline,
            spill: turn_spill.clone(),
            ptc: self.ptc.clone(),
            fs_observations: self.fs_observations.clone(),
            coordination: Arc::clone(&coordination),
            static_providers: self.tool_providers.clone(),
            dynamic_providers: Arc::clone(&self.dynamic_tool_providers),
            host_slot: Arc::clone(&host_slot),
        };
        // Enter the driver even when discovery is interrupted so the
        // cancellation is closed with a durable turn end and inbox cleanup.
        let initial_step = tool_step_provider
            .discover_with_cancel(&session, turn, 1, Some(cancel)).await?.unwrap_or_default();

        let current_model = super::token_quota_model::QuotaMeteredModel::wrap(
            super::turn_overrides::wrap_system_prompt_override(
                super::workspace_model::WorkspaceModel::for_turn(
                    selected.port,
                    &tool_step_provider,
                    &session,
                    self.attachments.clone(),
                ),
                prompt_override.clone(),
            ),
            self.turn_quota.clone(),
            tool_step_provider.session_tenant_id.clone(),
            session_id.to_string(),
            turn,
        );

        let model_name = if preset.model == "inherit" || preset.model.trim().is_empty() {
            selected.name
        } else {
            preset.model.clone()
        };

        let header = EpochHeader {
            provider: selected.provider,
            model: model_name,
            reasoning_effort: None,
            max_tokens: preset.max_tokens,
            tool_names: initial_step.tool_names(),
        };

        let summarizer: Arc<dyn CompactionSummarizerPort> = if selected.intelligent {
            Arc::new(TurnSummarizer {
                inner: PrefixReusingLlmSummarizer {
                    model: Arc::clone(&current_model),
                    header: header.clone(),
                    tools: initial_step.definitions(),
                },
                cancel: cancel.clone(),
            })
        } else {
            Arc::new(ExtractiveCompactionSummarizer)
        };

        let image_authority = self.attachments.as_ref().map(|store| {
            Arc::new(LocalImageOffloadAuthority::for_tenant(
                Arc::clone(store),
                session_tenant_id.clone(),
            )) as Arc<dyn agistack_core::agent::image_offload::ImageOffloadAuthority>
        });

        let compaction_seam = Arc::new(CompactionSeam {
            policy: selected.compaction,
            meter: Arc::clone(&slot.token_meter)
                as Arc<dyn agistack_core::agent::compaction_seam::TokenMeterPort>,
            summarizer,
            spills: turn_spill.clone(),
            image_authority,
            provider: header.provider.clone(),
            model: header.model.clone(),
            generation_digest: "harness-v2".into(),
        });

        let broadcasted_len = Arc::new(AtomicUsize::new(persisted_len));
        let broadcast_hook = BroadcastLoopHook {
            fs_effects: self.fs_observations.clone(),
            session_id: session_id.to_string(),
            tenant_id: broadcast_tenant.clone(),
            tool_principal,
            pre_step_ctx,
            tx: self.events_tx.clone(),
            journal: journal.clone(),
            broadcasted_len: Arc::clone(&broadcasted_len),
            event_bus: self.event_bus.clone(),
            inbox: Arc::clone(&slot.inbox),
            inbox_state_tx: slot.inbox_state_tx.clone(),
            pending_lane_marks: Arc::clone(&pending_lane_marks),
            durable_inbox: self.durable_inbox.clone(),
            pending_durable_acks: Arc::clone(&pending_durable_acks),
            pending_requeue: Arc::clone(&pending_requeue),
            projections: Arc::clone(&slot.projections),
            projection_checkpoints: self.projection_checkpoints.clone(),
            approvals: self.approvals.clone(),
            host_slot: Arc::clone(&host_slot),
            coordination: Arc::clone(&coordination),
        };
        let hook = CompactionLoopHook::new(
            broadcast_hook,
            compaction_seam,
            journal.clone(),
            Arc::new(SystemClock),
        );
        let hook = if self.stream_resolver.is_some() {
            hook
        } else {
            let policy = Arc::clone(&self.compaction_policy);
            hook.with_live_policy(Arc::new(move || policy.get().as_ref().clone()))
        };

        if let Some(message)=identity {
            let parent=resume.as_ref().map(|cp|serde_json::json!({
                "message":cp.parent_message,"tail":cp.tail,"revision":cp.revision,"turn":cp.turn,"step":cp.step
            }));
            let effective_overrides = super::TurnExecutionOverrides {
                allowed_tools_override: allowed_tools_override.clone(),
                system_prompt_override: prompt_override.clone(),
                max_steps_override: max_steps_override.filter(|&m| m > 0),
            };
            let mut bound_payload = serde_json::json!({
                "message": message,
                "turn": turn,
                "policy": policy_digest,
                "limit": max_steps,
                "parent": parent,
                "operation_attempt": operation_attempt,
                "preset_id": preset.id,
            });
            if !effective_overrides.is_empty() {
                bound_payload["overrides"] = serde_json::to_value(&effective_overrides)
                    .map_err(|_| CoreError::Storage("invalid checkpoint overrides".into()))?;
            }
            session.append(SessionEventPayload::PluginCustom{
                plugin_id:agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID.into(),event_type:"operation.bound.v1".into(),
                payload:bound_payload
            },now_ms,None,vec![],"harness-v2",true)?;
        }

        let driver = AgentLoopDriver {
            model: current_model.as_ref(),
            tools: host_slot.as_ref(),
            pipeline: self.pipeline.as_ref(),
            spill: turn_spill.as_deref(),
            hooks: &hook,
            clock: &SystemClock,
            max_steps_per_turn: max_steps,
        };

        let wall_cap = match (self.config.max_turn_wall_ms, self.config.subagent_wall_timeout_ms) {
            (0, sub) if depth > 0 => sub,
            (turn_cap, sub) if depth > 0 && sub > 0 => turn_cap.min(sub),
            (turn_cap, _) => turn_cap,
        };
        let budget = CostBudget {
            max_rounds: Some(max_steps as u64),
            max_tokens: (self.config.max_turn_tokens > 0).then_some(self.config.max_turn_tokens),
            max_tool_calls: None,
            max_cost_micro_usd: (self.config.max_turn_cost_micro_usd > 0)
                .then_some(self.config.max_turn_cost_micro_usd),
            max_wall_ms: (wall_cap > 0).then_some(wall_cap),
        };
        if clear_pending {
            self.approvals.clear_pending(session_id);
        }
        let turn_res = driver
            .run_with_retrieval(
                &mut session,
                TurnRunOptions {
                    turn,
                    header: &header,
                    tool_step_provider: &tool_step_provider,
                    budget,
                    cancel: Some(cancel),
                    max_parallel_tool_calls: self.config.max_parallel_tool_calls,
                    generation_digest: "harness-v2",
                    context_window: selected.limit,
                }, resume.is_some(), retrieval,
            )
            .await;

        // CRITICAL DEKKER ORDERING: mark `turn_running = false` BEFORE draining `slot.inbox`
        // while still holding `slot.lock`. Any steer observing `turn_running == true` pushed
        // before this drain; any steer observing `turn_running == false` waits for its
        // per-(tenant, target) lane watermark to commit or for lock release.
        slot.set_turn_running(false);
        std::sync::atomic::fence(Ordering::SeqCst);

        let active_tenant = tool_step_provider.session_tenant_id.as_str();
        let mut post_turn_next_step = false;
        let mut flushed_first = false;
        loop {
            let stragglers = slot.inbox.drain_all_for_tenant(broadcast_tenant.as_deref());
            let mut straggler_next_step = false;
            let mut straggler_keys: Vec<String> = Vec::new();
            let mut straggler_lanes: Vec<(InboxTarget, u64)> = Vec::new();
            if !stragglers.is_empty() {
                let end_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
                for item in &stragglers {
                    if enqueue_session_input(&mut session, item.target, item.input.clone(), end_ms)
                        .is_ok()
                    {
                        if item.target == InboxTarget::NextStep {
                            straggler_next_step = true;
                        }
                        straggler_lanes.push((item.target, item.seq));
                        if let Some(key) = &item.durable_key {
                            straggler_keys.push(key.clone());
                        }
                    }
                }
            } else if flushed_first {
                break;
            }

            if turn_res.as_ref().is_ok_and(|r| matches!(r.reason, TurnEndReason::Aborted | TurnEndReason::MaxSteps | TurnEndReason::MaxTokens)) {
                let end_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
                super::stopped_turn::discard_steering(&mut session, end_ms)?;
            }

            let already_persisted = if !flushed_first {
                journal.persisted_len()
            } else {
                persisted_len
            };
            let already_broadcasted = broadcasted_len.load(Ordering::SeqCst);
            if let Err(err) = self
                .flush_and_broadcast(
                    slot,
                    &session,
                    FlushBroadcast {
                        session_id,
                        already_persisted,
                        already_broadcasted,
                        expected_tenant: verified_tenant.as_deref(),
                        broadcast_tenant: broadcast_tenant.as_deref(),
                        persistence: Some(turn_persistence.as_ref()),
                    },
                )
                .await
            {
                if !flushed_first {
                    let committed = journal.persisted_len();
                    pending_requeue.discard_ready(committed);
                    if !stragglers.is_empty() {
                        slot.inbox.requeue_front(stragglers);
                    }
                    let ready_keys = pending_durable_acks.take_ready(committed);
                    self.ack_durable_inbox_keys(&ready_keys).await;
                    let ready_lanes = pending_lane_marks.take_ready(committed);
                    slot.mark_lanes_flushed(active_tenant, &ready_lanes);
                    Err(err)?;
                } else {
                    if !stragglers.is_empty() {
                        slot.inbox.requeue_front(stragglers);
                    }
                    tracing::warn!(
                        session_id = %session_id,
                        error = %err,
                        "post-turn straggler flush failed after turn commit; requeued stragglers"
                    );
                    break;
                }
            }
            persisted_len = session.event_count();
            broadcasted_len.store(persisted_len, Ordering::SeqCst);
            pending_requeue.discard_ready(persisted_len);
            post_turn_next_step |= straggler_next_step;
            let mut ready_keys = pending_durable_acks.take_ready(persisted_len);
            ready_keys.extend(straggler_keys);
            self.ack_durable_inbox_keys(&ready_keys).await;
            let mut ready_lanes = pending_lane_marks.take_ready(persisted_len);
            ready_lanes.extend(straggler_lanes);
            slot.mark_lanes_flushed(active_tenant, &ready_lanes);
            flushed_first = true;
            if !slot.inbox.has_items_for_tenant(broadcast_tenant.as_deref()) {
                break;
            }
        }

        requeue_guard.disarm();
        Ok((turn_res, post_turn_next_step))
        }),
        )
        .await;
        outcome
    }
}
