//! Follow the shared, non-secret model selection on published cloud instances.
//! A peer rebuilds the handle through its own scoped vault. It never calls
//! /configure or mirrors plugin settings back into shared storage.
use super::binding::matches_binding;
use super::llm_catalog_dto::{active_context_limit, LlmRouteDeps, ACTIVE_BINDING_STORAGE_KEY};
use super::llm_secrets::{
    build_model_from_settings_via_host, HostModelBuildContext, RouterModel, LLM_SECRET_TENANT,
};
use agistack_harness::event_contracts::TOPIC_LLM_REBIND;
use agistack_llm_router_contracts::BoundModelHandle;
use agistack_plugin_sdk::native::{PrincipalContext, RuntimeError, RuntimeResult, ScopedHostApi};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

// One indexed read per tick, independent of traffic. No dedicated database
// connection, no credentials in notifications, and no missed wakeups on reconnect.
const REFRESH: Duration = Duration::from_millis(500);

impl LlmRouteDeps {
    /// Both /configure and the follower hold write_gate. Publish the handle,
    /// route metadata and the last committed KV snapshot as one local change.
    pub(super) fn install_selection(
        &self,
        host: &ScopedHostApi,
        resolved: &RouterModel,
        base: &str,
        context_limit: Option<u64>,
        binding: Value,
    ) -> RuntimeResult<u64> {
        let RouterModel {
            selection: (provider, model, port, intel),
            endpoint,
        } = resolved;
        let _commit = self
            .rebind_commit_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !host.is_current() {
            return Err(RuntimeError::Other(
                "model configuration changed owner".into(),
            ));
        }
        host.model_bind(
            provider.clone(),
            model.clone(),
            *intel,
            context_limit.map(|n| n as usize),
            Arc::new(BoundModelHandle(Arc::clone(port))),
        )?;
        let generation = self.rebind_gen.fetch_add(1, Ordering::AcqRel) + 1;
        *self
            .applied_binding
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(binding);
        *self.active_meta.write().unwrap_or_else(|e| e.into_inner()) =
            (provider.clone(), model.clone(), *intel);
        *self
            .active_base_url
            .write()
            .unwrap_or_else(|e| e.into_inner()) = base.to_owned();
        *self
            .bound_endpoint
            .write()
            .unwrap_or_else(|e| e.into_inner()) = endpoint.clone();
        self.committed_gen.store(generation, Ordering::Release);
        Ok(generation)
    }

    pub(super) fn follow_selection(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let deps = self.clone();
        let live = host.clone();
        host.on_published(move || async move {
            let reader = live.clone();
            let task = tokio::spawn(async move {
                let mut failed = false;
                loop {
                    tokio::time::sleep(REFRESH).await;
                    if !reader.is_current() {
                        break;
                    }
                    let error = deps.refresh_selection(&reader).await.is_err();
                    if error && !failed {
                        tracing::warn!("cannot refresh shared model selection, will retry");
                    }
                    failed = error;
                }
            });
            live.on_dispose_sync(move || task.abort());
        })
    }

    async fn refresh_selection(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let generation = self.rebind_gen.load(Ordering::Acquire);
        let Some(binding) = host
            .storage_get(LLM_SECRET_TENANT, ACTIVE_BINDING_STORAGE_KEY)
            .await?
        else {
            return Ok(());
        };
        if self
            .applied_binding
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            == Some(&binding)
        {
            return Ok(());
        }
        let invalid = || RuntimeError::Other("invalid shared model selection".into());
        let string = |key: &str| binding.get(key).and_then(Value::as_str).ok_or_else(invalid);
        let provider = string("provider")?;
        let model = string("model")?;
        let base = string("base_url")?;
        if !matches_binding(&binding, provider, model, base) || base.trim() != base {
            return Err(invalid());
        }
        let catalog = self.registry.snapshot();
        let resolved = build_model_from_settings_via_host(
            provider,
            model,
            (!base.is_empty()).then_some(base),
            None,
            HostModelBuildContext {
                host,
                image_resolver: self.image_resolver.clone(),
                catalog: &catalog,
                allow_loopback: self.allow_loopback,
            },
        )
        .await
        .map_err(|_| invalid())?;
        let (p, m, _, intel) = &resolved.selection;
        if p != provider || m != model {
            return Err(invalid());
        }
        let context_limit = active_context_limit(&catalog, provider, model);
        let payload = json!({
            "provider": provider, "model": model,
            "llm_intelligence": intel, "context_limit": context_limit,
        });
        // Never queue behind an interactive edit. Vault resolution can race a
        // remote switch, local edit or replacement, so validate after all I/O.
        let Some(current) = host
            .storage_get(LLM_SECRET_TENANT, ACTIVE_BINDING_STORAGE_KEY)
            .await?
        else {
            return Ok(());
        };
        let Ok(writer) = self.write_gate.try_lock() else {
            return Ok(());
        };
        if current != binding || generation != self.rebind_gen.load(Ordering::Acquire) {
            return Ok(());
        }
        let installed = self.install_selection(host, &resolved, base, context_limit, current)?;
        drop(writer);
        if host.is_current() && self.rebind_gen.load(Ordering::Acquire) == installed {
            host.events_publish(&PrincipalContext::system(), TOPIC_LLM_REBIND, payload)
                .await?;
        }
        Ok(())
    }
}
