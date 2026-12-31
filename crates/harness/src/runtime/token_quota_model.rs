//! Per-step `MonthlyModelTokens` budget gating and usage recording wrapper around
//! [`SurfaceModelPort`] (D-4).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use agistack_core::agent::loop_driver::{
    LoopCancellation, ModelStepOutput, ModelStepRequest, StepRoute, SurfaceModelPort,
};
use agistack_core::agent::session::{CompactStreamFrame, DerivedModelMessage, EpochHeader};
use agistack_core::ports::CoreResult;
use async_trait::async_trait;
use uuid::Uuid;

use crate::runtime::turn_quota::{ModelTokenUsageRecord, TurnQuotaPort, TurnQuotaRejection};

/// Wraps a [`SurfaceModelPort`] so every LLM step:
/// 1. Checks `MonthlyModelTokens` budget before calling the provider (terminating immediately
///    with `CoreError::Harness("QUOTA_EXCEEDED: ...")` if over budget, keeping
///    `CoreError::TurnQuotaExceeded` strictly reserved for pre-dispatch rejections with zero
///    side effects).
/// 2. Records emitted `TokenUsage` synchronously into `TurnQuotaPort::record_model_token_usage`
///    upon step completion before returning, so the very next step observes updated usage.
pub(crate) struct QuotaMeteredModel {
    inner: Arc<dyn SurfaceModelPort>,
    port: Arc<dyn TurnQuotaPort>,
    tenant_id: String,
    session_id: String,
    turn: u32,
    run_nonce: String,
    step_seq: AtomicU64,
}

impl QuotaMeteredModel {
    pub(crate) fn wrap(
        inner: Arc<dyn SurfaceModelPort>,
        port: Option<Arc<dyn TurnQuotaPort>>,
        tenant_id: String,
        session_id: String,
        turn: u32,
    ) -> Arc<dyn SurfaceModelPort> {
        let Some(port) = port else {
            return inner;
        };
        Arc::new(Self {
            inner,
            port,
            tenant_id,
            session_id,
            turn,
            run_nonce: Uuid::new_v4().simple().to_string(),
            step_seq: AtomicU64::new(1),
        })
    }

    async fn check_budget(&self) -> CoreResult<()> {
        self.port
            .check_monthly_token_budget(&self.tenant_id)
            .await
            .map_err(TurnQuotaRejection::into_core_error)
    }

    async fn record_step_usage(
        &self,
        header: &EpochHeader,
        step: u32,
        out: &CoreResult<ModelStepOutput>,
    ) {
        let (usage, route) = match out {
            Ok(output) => (output.usage.as_ref(), output.resolved_route.as_ref()),
            Err(agistack_core::ports::CoreError::OutputLimit(usage)) => (Some(usage), None),
            Err(_) => return,
        };
        let Some(usage) = usage else { return };
        let seq = self.step_seq.fetch_add(1, Ordering::Relaxed);
        let cache_read_tokens = usage.cached_tokens;
        let cache_creation_tokens = usage.cache_write_tokens;
        // Both OpenAI and Anthropic adapters populate `prompt_tokens` inclusive of cached
        // and cache-write tokens, so subtract them to obtain uncached input tokens without
        // double-counting when `count_cache_tokens == true`.
        let input_tokens = usage
            .prompt_tokens
            .saturating_sub(cache_read_tokens.saturating_add(cache_creation_tokens));
        let output_tokens = usage.completion_tokens;
        if input_tokens == 0
            && output_tokens == 0
            && cache_read_tokens == 0
            && cache_creation_tokens == 0
        {
            return;
        }
        let (provider_id, model_id) = match route {
            Some(route) => (route.provider.clone(), route.model.clone()),
            None => (header.provider.clone(), header.model.clone()),
        };
        let record = ModelTokenUsageRecord {
            tenant_id: self.tenant_id.clone(),
            user_id: None,
            session_id: self.session_id.clone(),
            provider_id,
            model_id,
            resource_ref: format!("session/{}/turn/{}/step/{step}", self.session_id, self.turn),
            idempotency_key: format!(
                "tok:{}:{}:{}:{}:{seq}",
                self.tenant_id, self.session_id, self.turn, self.run_nonce
            ),
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
        };
        if let Err(err) = self.port.record_model_token_usage(record).await {
            tracing::warn!(
                tenant_id = %self.tenant_id,
                session_id = %self.session_id,
                turn = self.turn,
                step,
                error = ?err,
                "failed to record monthly model token usage"
            );
        }
    }
}

#[async_trait]
impl SurfaceModelPort for QuotaMeteredModel {
    async fn generate_step(
        &self,
        header: &EpochHeader,
        messages: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        self.check_budget().await?;
        let out = self.inner.generate_step(header, messages).await;
        self.record_step_usage(header, 0, &out).await;
        out
    }

    async fn stream_step(
        &self,
        request: &ModelStepRequest<'_>,
        on_frame: &(dyn Fn(CompactStreamFrame) + Send + Sync),
        cancel: Option<&LoopCancellation>,
    ) -> CoreResult<ModelStepOutput> {
        self.check_budget().await?;
        let out = self.inner.stream_step(request, on_frame, cancel).await;
        self.record_step_usage(request.header, request.step, &out)
            .await;
        out
    }

    async fn stream_attempt(
        &self,
        request: &ModelStepRequest<'_>,
        on_frame: &(dyn Fn(CompactStreamFrame) + Send + Sync),
        cancel: Option<&LoopCancellation>,
        route: &StepRoute,
    ) -> CoreResult<ModelStepOutput> {
        self.check_budget().await?;
        let out = self
            .inner
            .stream_attempt(request, on_frame, cancel, route)
            .await;
        self.record_step_usage(request.header, request.step, &out)
            .await;
        out
    }
}
