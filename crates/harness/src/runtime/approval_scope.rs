//! One dispatch scope, never a switch on the shared runtime.
use std::future::Future;

tokio::task_local! {
    static UNATTENDED: bool;
}

pub fn is_unattended() -> bool {
    UNATTENDED.try_with(|value| *value).unwrap_or(false)
}

/// Capture before spawning. A spawned future runs outside its parent's task locals.
pub fn inherit_approval_scope<F: Future>(work: F) -> impl Future<Output = F::Output> {
    UNATTENDED.scope(is_unattended(), work)
}

/// Persist the usual human decision point, but release the worker immediately.
pub async fn without_inline_approval<F: Future>(work: F) -> F::Output {
    UNATTENDED.scope(true, work).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn detached_children_inherit_only_their_own_dispatch_scope() {
        let mut background = tokio::task::JoinSet::new();
        without_inline_approval(async {
            background.spawn(inherit_approval_scope(async { is_unattended() }));
        })
        .await;
        let online = tokio::spawn(inherit_approval_scope(async { is_unattended() }));
        assert!(background.join_next().await.unwrap().unwrap());
        assert!(!online.await.unwrap());
        assert!(!is_unattended());
    }
}
