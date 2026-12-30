//! An image can be revoked while the router, a codec or DNS is pending.
//! Recheck the originating scope immediately before a provider submission.
//! A refused body never reaches the transport. Its caller can rebuild the
//! request without revocable media, preserving user text and attachments.
use agistack_core::ports::{CoreError, CoreResult};
use futures::future::BoxFuture;
use std::future::Future;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct Permit {
    check: Box<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
    refused: AtomicBool,
}

tokio::task_local! {
    static PERMIT: Arc<Permit>;
}

/// None means the body was rejected locally before dispatch.
pub async fn with_permit<T>(
    check: impl Fn() -> BoxFuture<'static, bool> + Send + Sync + 'static,
    request: impl Future<Output = CoreResult<T>>,
) -> Option<CoreResult<T>> {
    let permit = Arc::new(Permit {
        check: Box::new(check),
        refused: AtomicBool::new(false),
    });
    let result = PERMIT.scope(permit.clone(), request).await;
    if result.is_err() && permit.refused.load(Ordering::Acquire) {
        return None;
    }
    Some(result)
}

pub(crate) async fn check() -> CoreResult<()> {
    let Ok(permit) = PERMIT.try_with(Arc::clone) else {
        return Ok(());
    };
    if permit.refused.load(Ordering::Acquire) || !(permit.check)().await {
        permit.refused.store(true, Ordering::Release);
        return Err(CoreError::Llm("MEDIA_PERMISSION_REVOKED".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn revocation_during_routing_prevents_dispatch_but_does_not_leak_to_future_turns() {
        let sharing = Arc::new(AtomicBool::new(true));
        let allow = sharing.clone();
        let request = async {
            check().await?;
            tokio::task::yield_now().await;
            sharing.store(false, Ordering::Release);
            check().await?;
            panic!("revoked body reached the provider")
        };
        let sent: Option<CoreResult<()>> = with_permit(
            move || Box::pin(std::future::ready(allow.load(Ordering::Acquire))),
            request,
        )
        .await;
        assert!(sent.is_none());
        check().await.unwrap();
    }
}
