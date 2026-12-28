//! First-turn surface seeding and interrupted compaction recovery helpers for
//! [`super::HarnessRuntime`].

use agistack_core::agent::compaction::{
    close_interrupted_compaction, open_compaction, CompactionRequest,
};
use agistack_core::agent::session::{
    ContentBlock, MessageSource, SessionEventPayload, SessionHeader, SessionLog, SessionMetaUpdate,
    SessionPersistencePort, SurfaceOp,
};
use agistack_core::ports::{CoreError, CoreResult};
use agistack_runtime::PrincipalContext;

use crate::preset::AgentPreset;
use crate::runtime::prompt_assembler::SystemPromptAssembler;
use crate::runtime::HarnessRuntime;

pub(super) struct FirstSurfaceInit<'a> {
    pub session_id: &'a str,
    pub verified_tenant: Option<&'a str>,
    pub tool_principal: &'a PrincipalContext,
    pub preset: &'a AgentPreset,
    pub prompt: &'a str,
    pub source: &'a MessageSource,
    pub header_workspace_root: Option<&'a str>,
    pub now_ms: u64,
}

impl HarnessRuntime {
    pub(super) async fn close_stale_compaction_if_open(
        &self,
        session: &mut SessionLog,
        persistence: &dyn SessionPersistencePort,
        session_id: &str,
        now_ms: u64,
    ) {
        let Some(open_id) = open_compaction(session).map(str::to_owned) else {
            return;
        };
        let open_meta = session.iter_events().rev().find_map(|ev| {
            if let SessionEventPayload::CompactionStart {
                compaction_id,
                turn,
            } = &ev.payload
            {
                if compaction_id == &open_id {
                    return Some((*turn, ev.generation_digest.clone()));
                }
            }
            None
        });
        if let Some((start_turn, gen_digest)) = open_meta {
            let (provider, model) = self.current_provider_model();
            let req = CompactionRequest {
                id: &open_id,
                start_seq: 0,
                end_seq: 0,
                turn: start_turn,
                timestamp_ms: now_ms,
                provider: &provider,
                model: &model,
                generation_digest: &gen_digest,
            };
            if let Err(err) = close_interrupted_compaction(session, persistence, req).await {
                tracing::warn!(
                    session_id = %session_id,
                    compaction_id = %open_id,
                    error = %err,
                    "failed to close interrupted compaction marker"
                );
            }
        }
    }

    pub(super) async fn initialize_first_surface_turn(
        &self,
        session: &mut SessionLog,
        init: FirstSurfaceInit<'_>,
    ) -> CoreResult<()> {
        let FirstSurfaceInit {
            session_id,
            verified_tenant,
            tool_principal,
            preset,
            prompt,
            source,
            header_workspace_root,
            now_ms,
        } = init;
        let static_prompt = SystemPromptAssembler::assemble_static_prompt(
            self.event_bus.as_ref(),
            session_id,
            tool_principal,
            preset,
        )
        .await;
        let auto_title = if matches!(source, MessageSource::User) && !prompt.trim().is_empty() {
            Some(prompt.trim().chars().take(80).collect())
        } else {
            None
        };
        if let Some(expected) = verified_tenant {
            let hdr = self.verify_session_tenant(session_id, expected).await?;
            let title_to_set = if hdr
                .title
                .as_deref()
                .map(str::trim)
                .is_some_and(|t| !t.is_empty())
            {
                None
            } else {
                auto_title
            };
            let updated = self
                .persistence
                .update_session_meta_for_tenant(
                    session_id,
                    expected,
                    &SessionMetaUpdate {
                        title: title_to_set,
                        workspace_root: None,
                        pinned: None,
                        archived: None,
                    },
                    now_ms,
                )
                .await?;
            if !updated {
                let _ = self.verify_session_tenant(session_id, expected).await?;
                return Err(CoreError::Storage(format!(
                    "session '{session_id}' was deleted"
                )));
            }
        } else {
            let existing = self.persistence.read_header(session_id).await?;
            let title = existing
                .as_ref()
                .and_then(|h| h.title.clone())
                .filter(|t| !t.trim().is_empty())
                .or(auto_title);
            let existing_tenant = existing
                .as_ref()
                .map(|h| h.tenant_id.trim())
                .filter(|t| !t.is_empty())
                .unwrap_or("default")
                .to_string();
            let _ = self
                .persistence
                .write_header(&SessionHeader {
                    visibility: existing
                        .as_ref()
                        .map(|h| h.visibility.clone())
                        .unwrap_or_default(),
                    session_id: session_id.to_string(),
                    tenant_id: existing_tenant,
                    format_version: 3,
                    parent_session_id: existing.as_ref().and_then(|h| h.parent_session_id.clone()),
                    inherited_event_count: existing.as_ref().map_or(0, |h| h.inherited_event_count),
                    agent_preset: Some(preset.id.clone()),
                    title,
                    workspace_root: existing.as_ref().and_then(|h| h.workspace_root.clone()),
                    workspace_binding: existing.as_ref().and_then(|h| h.workspace_binding.clone()),
                    pinned: existing.as_ref().is_some_and(|h| h.pinned),
                    archived: existing.as_ref().is_some_and(|h| h.archived),
                    created_at_ms: existing.as_ref().map_or(now_ms, |h| h.created_at_ms),
                    updated_at_ms: now_ms,
                })
                .await;
        }
        if !static_prompt.trim().is_empty() {
            session.append(
                SessionEventPayload::SystemMessage {
                    turn: 0,
                    step: 0,
                    content: vec![ContentBlock::Text {
                        text: static_prompt,
                    }],
                    source_id: preset.id.clone(),
                    reset: false,
                },
                now_ms,
                Some(SurfaceOp::Append),
                vec![],
                "harness-v2",
                false,
            )?;
        }
        if let Some(ws) = header_workspace_root
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if session.fold_workspace_root(None).is_none() {
                session.append(
                    SessionEventPayload::WorkspaceRootChanged {
                        workspace_root: ws.to_string(),
                    },
                    now_ms,
                    None,
                    vec![],
                    "harness-v2",
                    false,
                )?;
            }
        }
        Ok(())
    }
}
