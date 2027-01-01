//! Keep the selected model activation admitted through the whole turn,
//! including concurrent tools and delayed retries. Snapshotting the model
//! for an unrelated request does not itself occupy a drain slot.
use std::sync::Arc;

use agistack_core::agent::loop_driver::{
    LoopCancellation, ModelStepOutput, ModelStepRequest, StepRoute, SurfaceModelPort,
};
use agistack_core::agent::session::{CompactStreamFrame, DerivedModelMessage, EpochHeader};
use agistack_core::ports::CoreResult;
use agistack_llm_router_contracts::BoundModelHandle;
use agistack_runtime::{host_ports::AdmittedModel, HostKernel, HostModelMetadata};

pub(super) fn resolve(
    kernel: &HostKernel,
) -> Option<(HostModelMetadata, Arc<dyn SurfaceModelPort>)> {
    let (metadata, model) = kernel.execution_model_handle::<BoundModelHandle>()?;
    Some((metadata, Arc::new(TurnPort { model })))
}

struct TurnPort {
    model: AdmittedModel<BoundModelHandle>,
}

#[async_trait::async_trait]
impl SurfaceModelPort for TurnPort {
    async fn generate_step(
        &self,
        header: &EpochHeader,
        messages: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        self.model.0.generate_step(header, messages).await
    }

    async fn stream_step(
        &self,
        request: &ModelStepRequest<'_>,
        on_frame: &(dyn Fn(CompactStreamFrame) + Send + Sync),
        cancel: Option<&LoopCancellation>,
    ) -> CoreResult<ModelStepOutput> {
        self.model.0.stream_step(request, on_frame, cancel).await
    }

    async fn stream_attempt(
        &self,
        request: &ModelStepRequest<'_>,
        on_frame: &(dyn Fn(CompactStreamFrame) + Send + Sync),
        cancel: Option<&LoopCancellation>,
        route: &StepRoute,
    ) -> CoreResult<ModelStepOutput> {
        self.model
            .0
            .stream_attempt(request, on_frame, cancel, route)
            .await
    }
}
