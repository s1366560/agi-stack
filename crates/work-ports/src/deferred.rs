//! A guest can renew its journal lease while an individual provider call
//! is outstanding. Poll the same future under the original execution context.
//! No detached work, serializable task key, or caller-supplied identity.
use super::*;
use agistack_runtime::{EventEnvelope, ResourceOrigin};
use std::{cell::RefCell, future::Future, pin::Pin, time::Duration};

type Call = Pin<Box<dyn Future<Output = RuntimeResult<Value>> + Send>>;
struct Pending {
    event: Arc<EventEnvelope>,
    call: Call,
}
tokio::task_local! {
    static CURRENT: RefCell<Option<Pending>>;
}

pub(super) async fn scope<F: Future>(work: F) -> F::Output {
    CURRENT.scope(RefCell::new(None), work).await
}

async fn advance(
    event: &Arc<EventEnvelope>,
    start: Option<Call>,
    slice: Duration,
) -> RuntimeResult<Value> {
    let mut call = CURRENT
        .try_with(|slot| {
            let mut pending = slot.borrow_mut();
            match start {
                Some(call) if pending.is_none() => Ok(call),
                None if pending
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(event, &p.event)) =>
                {
                    pending.take().map(|p| p.call).ok_or_else(denied)
                }
                _ => Err(denied()),
            }
        })
        .map_err(|_| denied())??;
    match tokio::time::timeout(slice, &mut call).await {
        Ok(result) => Ok(json!({"reply":result?})),
        Err(_) => {
            CURRENT.with(|slot| {
                *slot.borrow_mut() = Some(Pending {
                    event: event.clone(),
                    call,
                })
            });
            Ok(json!({"pending":true}))
        }
    }
}

pub(super) async fn request(
    host: ScopedHostApi,
    principal: &PrincipalContext,
    mut body: Value,
    origin: &ResourceOrigin,
) -> RuntimeResult<Value> {
    let ResourceOrigin::Event(event) = origin else {
        return Err(denied());
    };
    if event.source_plugin != PACKAGE
        || event.topic != TICK
        || principal.tenant_id != event.tenant_id
        || principal.user_id != event.user_id
    {
        return Err(denied());
    }
    let start = match body["op"].as_str() {
        Some("worker_start") => {
            let request = body["request"].take();
            let seconds = match request["op"].as_str() {
                Some("tools.invoke") => 125,
                Some("bot.acp.v1") => 12,
                _ => return Err(denied()),
            };
            let caller = principal.clone();
            let call: Call = Box::pin(async move {
                tokio::time::timeout(
                    Duration::from_secs(seconds),
                    tools::call(&host, &caller, request),
                )
                .await
                .map_err(|_| denied())?
            });
            Some(call)
        }
        Some("worker_poll") => None,
        _ => return Err(denied()),
    };
    advance(event, start, Duration::from_secs(1)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn a_slow_call_resumes_only_inside_its_tick_without_replaying() {
        let env = Arc::new(EventEnvelope::new(
            TICK,
            PACKAGE,
            &PrincipalContext::system(),
            Value::Null,
        ));
        let other = Arc::new((*env).clone());
        let count = Arc::new(AtomicUsize::new(0));
        let called = count.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<Value>();
        let start: Call = Box::pin(async move {
            called.fetch_add(1, Ordering::Relaxed);
            rx.await.map_err(|_| denied())
        });
        scope(async {
            let value = advance(&env, Some(start), Duration::from_millis(5))
                .await
                .unwrap();
            assert_eq!(value, json!({"pending":true}));
            assert!(advance(&other, None, Duration::ZERO).await.is_err());
            tx.send(json!("receipt")).unwrap();
            let value = advance(&env, None, Duration::from_millis(5)).await.unwrap();
            assert_eq!(value["reply"], "receipt");
            assert!(advance(&env, None, Duration::ZERO).await.is_err());
        })
        .await;
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(advance(&env, None, Duration::ZERO).await.is_err());
    }

    #[tokio::test]
    async fn leaving_the_worker_drops_its_pending_provider_call() {
        let env = Arc::new(EventEnvelope::new(
            TICK,
            PACKAGE,
            &PrincipalContext::system(),
            Value::Null,
        ));
        let (tx, rx) = tokio::sync::oneshot::channel::<Value>();
        scope(async {
            let call: Call = Box::pin(async move { rx.await.map_err(|_| denied()) });
            assert_eq!(
                advance(&env, Some(call), Duration::ZERO).await.unwrap()["pending"],
                true
            );
        })
        .await;
        assert!(tx.is_closed());
    }
}
