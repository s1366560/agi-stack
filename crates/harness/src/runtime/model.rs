//! Freeze metadata, protocol and compaction together before
//! persisting input. A missing plugin cannot fall through to an echo model.
use super::*;

type Stream = (
    agistack_runtime::HostModelMetadata,
    Arc<dyn SurfaceModelPort>,
);
pub(super) type Resolver = dyn Fn() -> Option<Stream> + Send + Sync;
pub(crate) struct TurnModel {
    pub port: Arc<dyn SurfaceModelPort>,
    pub provider: String,
    pub name: String,
    pub intelligent: bool,
    pub limit: Option<u64>,
    pub compaction: CompactionPolicy,
}

impl HarnessRuntime {
    pub fn with_model_stream(
        mut self,
        resolve: impl Fn() -> Option<Stream> + Send + Sync + 'static,
    ) -> Self {
        self.stream_resolver = Some(Arc::new(resolve));
        self
    }
    /// Resolve the same authorized binding as a turn without running a model.
    pub fn execution_model_metadata(&self) -> Option<agistack_runtime::HostModelMetadata> {
        let resolve = self.stream_resolver.as_ref()?;
        resolve().map(|(meta, _)| meta)
    }

    /// Commands with a durable receipt promise task execution. A model can
    /// disappear or switch to echo between the UI check and actor admission.
    /// Direct offline probes and explicitly injected standalone ports remain usable.
    pub(super) fn admitted_model(&self, journaled: bool) -> CoreResult<TurnModel> {
        let selected = self.turn_model()?;
        if journaled && self.stream_resolver.is_some() && !selected.intelligent {
            return Err(CoreError::Tool(
                "MODEL_UNAVAILABLE: no authorized model provider".into(),
            ));
        }
        Ok(selected)
    }

    pub(crate) fn turn_model(&self) -> CoreResult<TurnModel> {
        let Some(resolve) = &self.stream_resolver else {
            let (provider, name) = self.current_provider_model();
            return Ok(TurnModel {
                provider,
                name,
                port: self.active_model(),
                intelligent: *self.use_llm_compaction.get(),
                limit: self.model_context_window(),
                compaction: self.compaction_policy(),
            });
        };
        let (meta, port) = resolve().ok_or_else(|| {
            CoreError::Tool("MODEL_UNAVAILABLE: no authorized model provider".into())
        })?;
        let limit = meta.context_limit.map(|n| n as u64).filter(|n| *n > 0);
        Ok(TurnModel {
            provider: meta.provider,
            name: meta.model,
            port,
            intelligent: meta.llm_intelligence,
            limit,
            compaction: limit
                .map(|n| self.base_compaction.with_context_limit(n))
                .unwrap_or_else(|| self.base_compaction.clone()),
        })
    }

    pub fn rebind_model(
        &self,
        provider: impl Into<String>,
        model_name: impl Into<String>,
        model: Arc<dyn SurfaceModelPort>,
        enable_llm_intelligence: bool,
    ) {
        self.rebind_model_with_context_limit(
            provider,
            model_name,
            model,
            enable_llm_intelligence,
            None,
        );
    }

    pub fn rebind_model_with_context_limit(
        &self,
        provider: impl Into<String>,
        model_name: impl Into<String>,
        model: Arc<dyn SurfaceModelPort>,
        enable_llm_intelligence: bool,
        context_limit: Option<u64>,
    ) {
        let provider = provider.into();
        let model_name = model_name.into();
        self.model.set(model);
        self.provider_model.set((provider, model_name));
        self.use_llm_compaction.set(enable_llm_intelligence);
        let sanitized_limit = context_limit.filter(|&n| n > 0);
        self.model_context_window.set(sanitized_limit);
        let next_policy = match sanitized_limit {
            Some(limit) => self.base_compaction.with_context_limit(limit),
            None => self.base_compaction.clone(),
        };
        self.compaction_policy.set(next_policy);
    }

    pub fn current_provider_model(&self) -> (String, String) {
        self.provider_model.get().as_ref().clone()
    }

    pub fn compaction_policy(&self) -> CompactionPolicy {
        self.compaction_policy.get().as_ref().clone()
    }

    pub fn model_context_window(&self) -> Option<u64> {
        *self.model_context_window.get()
    }
}
