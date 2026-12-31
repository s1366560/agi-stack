//! A client provides only a decision. The failed tool call supplies the target.
//! Permission persistence belongs to CUA. Continuation intent is process-local.
use super::*;
use agistack_contracts::recovery::{
    AgentResumeRequest, DesktopReview, DesktopReviewAction as Action,
    DesktopReviewRequest as Request, DesktopReviewState as State, EffectStatus, RecoveryAction,
};
use agistack_plugin_sdk::native::journal::{JournalBatch, JournalEntry, JournalQuery};
use std::{collections::BTreeMap, time::Duration};
use tokio::sync::Mutex as AsyncMutex;

const DENIED: &str = "desktop.decline.v1";
const STARTED: &str = "desktop.system.v1";

#[derive(Default)]
pub(super) struct Reviews {
    // A device has one foreground OS authorization flow. Only its initiator
    // may cancel or claim it, even if several sessions see the OS grant.
    slots: AsyncMutex<BTreeMap<String, Wait>>,
}

#[derive(PartialEq, Clone)]
struct Wait {
    owner: (String, String, String),
    session: String,
    revision: u64,
    nonce: String,
    permission: String,
    system: Option<agistack_contracts::recovery::DesktopSystemPermission>,
}

fn stale() -> RuntimeError {
    error("STALE_OPERATION")
}

fn owner(store: &Store, id: &str) -> (String, String, String) {
    (
        store.principal.tenant_id.clone(),
        store.principal.user_id.clone(),
        store.channel(id),
    )
}

fn slot_for(r: &OperationReceipt) -> &str {
    match desktop::permission(r) {
        Some(("cua.permission.check", "application")) => &r.operation_id,
        _ => ":system",
    }
}

impl Wait {
    // Distinguish a delayed cancellation from a new wait on the same receipt.
    fn ticket(&self) -> String {
        format!("wait:{}", self.nonce)
    }

    fn owns(&self, store: &Store, r: &OperationReceipt) -> bool {
        self.owner == owner(store, &r.operation_id)
            && Some(self.revision) == r.revision
            && r.session_id.as_ref() == Some(&self.session)
    }
}

async fn recorded(store: &Store, category: &str, key: &str) -> RuntimeResult<bool> {
    let p = &store.principal;
    Ok(!store
        .journal
        .page(
            &p.tenant_id,
            &p.user_id,
            JournalQuery {
                category: category.into(),
                channel: store.channel(key),
                through: i64::MAX,
                reverse: true,
                limit: 1,
                ..Default::default()
            },
        )
        .await?
        .is_empty())
}

// Commit before opening a native pane. A lost response or a late retry must
// never arm automatic continuation after cancellation or a restart.
async fn record_once(store: &Store, category: &str, key: &str, sid: &str) -> RuntimeResult<bool> {
    let p = &store.principal;
    for _ in 0..16 {
        let (rev, state) = store
            .journal
            .load(&p.tenant_id, &p.user_id)
            .await?
            .unwrap_or((0, "{}".into()));
        if recorded(store, category, key).await? {
            return Ok(false);
        }
        let batch = JournalBatch {
            expected_revision: rev,
            body: state,
            append: vec![JournalEntry {
                category: category.into(),
                seq: rev.checked_add(1).ok_or_else(stale)?,
                channel: store.channel(key),
                item: sid.into(),
                body: "{}".into(),
            }],
            ..Default::default()
        };
        if store
            .journal
            .compare_and_append(&p.tenant_id, &p.user_id, batch)
            .await?
        {
            return Ok(true);
        }
    }
    Err(error("OPERATION_STORAGE"))
}

impl Operations {
    pub(super) async fn declined(&self, store: &Store, id: &str) -> RuntimeResult<bool> {
        recorded(store, DENIED, id).await
    }

    async fn project_review(
        &self,
        store: &Store,
        r: &OperationReceipt,
        action: &str,
        revision: &str,
    ) -> RuntimeResult<DesktopReview> {
        let ("cua.permission.check", permission) = desktop::permission(r).ok_or_else(stale)? else {
            return Err(stale());
        };
        if r.status != Status::Failed
            || r.revision.is_none()
            || store.host.runtime_profile() != "desktop"
            || store.principal.auth_method != "local_ipc"
            || !store.host.is_current()
            || !store.authorized()
        {
            return Err(stale());
        }
        let sid = r.session_id.as_deref().ok_or_else(stale)?;
        let record = store
            .lookup(&r.operation_id)
            .await?
            .filter(|row| {
                !row.remote
                    && row.sender.is_none()
                    && row.receipt.session_id == r.session_id
                    && row.receipt.revision == r.revision
                    && row.receipt.message_id == r.message_id
            })
            .ok_or_else(stale)?;
        let closed = r.successor_id.is_some() || self.declined(store, &r.operation_id).await?;
        let current = !closed && self.checked_checkpoint(store, r, None).await.is_ok();
        if !current && !matches!(action, "preview" | "downgrade" | "revoke") {
            return Err(stale());
        }
        let log = self
            .rt
            .load_session(sid)
            .await
            .map_err(|_| error("OPERATION_STORAGE"))?;
        let turn = OperationBinding::read(&record, log.iter_events())
            .owned_turn
            .ok_or_else(stale)?;
        let f = r.failure.as_ref().ok_or_else(stale)?;
        let target = desktop::target(&log, turn, &f.code)
            .filter(|t| t.is_object())
            .ok_or_else(stale)?;
        let payload = json!({
            "session_id": sid, "permission": permission, "target": target,
            "action": action, "revision": revision,
        });
        let call = store.host.events_request_to(
            &store.principal,
            "agistack.cua",
            "cua.permission.review",
            payload,
        );
        let reply = tokio::time::timeout(Duration::from_secs(10), call)
            .await
            .map_err(|_| stale())??;
        let mut review: DesktopReview = serde_json::from_value(reply).map_err(|_| stale())?;
        if action == "preview" && !current {
            review.state = if self.declined(store, &r.operation_id).await? {
                State::Declined
            } else if r.successor_id.is_some() && review.granted.is_some() {
                State::Allowed
            } else {
                State::Paused
            };
        }
        Ok(review)
    }

    pub(super) async fn desktop_preview(
        &self,
        store: &Store,
        r: &OperationReceipt,
    ) -> Option<DesktopReview> {
        let mut review = self.project_review(store, r, "preview", "").await.ok()?;
        let slots = self.reviews.slots.lock().await;
        if let Some(wait) = slots.get(slot_for(r)).filter(|w| {
            w.owns(store, r)
                && w.permission == review.revision
                && (review.state != State::System || review.system_permission == w.system)
                && matches!(review.state, State::System | State::Allowed)
        }) {
            review.state = State::Waiting;
            review.revision = wait.ticket();
        }
        Some(review)
    }

    pub(super) async fn review_desktop(
        &self,
        store: &Store,
        id: &str,
        req: Request,
    ) -> RuntimeResult<OperationReceipt> {
        if !valid_operation_id(&req.request_id) || req.permission_revision.len() > 256 {
            return Err(error("INVALID_OPERATION"));
        }
        let mut slots = self.reviews.slots.lock().await;
        let mut r = self.query(store, &req.session_id, id).await?;
        if r.revision != Some(req.expected_revision) {
            return Err(stale());
        }
        let key = slot_for(&r).to_owned();
        let slot = slots.get(&key);
        let owns = slot.is_some_and(|w| w.owns(store, &r));
        if req.action == Action::CancelAuto {
            if !owns || !slot.is_some_and(|w| w.ticket() == req.permission_revision) {
                return Err(stale());
            }
            slots.remove(&key);
            drop(slots);
            r.desktop_review = self.desktop_preview(store, &r).await;
            return Ok(r);
        }
        let mut view = self.project_review(store, &r, "preview", "").await?;
        if view.revision != req.permission_revision {
            return Err(stale());
        }
        let wait = Wait {
            owner: owner(store, id),
            session: req.session_id.clone(),
            revision: req.expected_revision,
            nonce: req.request_id.clone(),
            permission: view.revision.clone(),
            system: view.system_permission,
        };
        let mut arm = false;
        match req.action {
            Action::Decline if view.state == State::Request => {
                record_once(store, DENIED, id, &req.session_id).await?;
                view.state = State::Declined;
            }
            Action::RequestSystem if slot == Some(&wait) => {
                view.state = State::Waiting;
                view.revision = wait.ticket();
            }
            Action::RequestSystem if view.state == State::System && slot.is_none() => {
                let key = format!("{:x}", Sha256::digest(format!("{id}:{}", req.request_id)));
                if !record_once(store, STARTED, &key, &req.session_id).await? {
                    return Err(stale());
                }
                view = self
                    .project_review(store, &r, "request_system", &view.revision)
                    .await?;
                arm = true;
            }
            Action::Allow if view.state == State::Request => {
                view = self
                    .project_review(store, &r, "allow", &view.revision)
                    .await?;
                if view.state == State::CleanupRequired {
                    r.desktop_review = Some(view);
                    return Ok(r);
                }
                if view.state != State::Allowed {
                    return Err(stale());
                }
                arm = slot.is_none();
            }
            Action::Downgrade | Action::Revoke if view.granted.is_some() => {
                if owns {
                    slots.remove(&key);
                }
                let verb = if req.action == Action::Downgrade {
                    "downgrade"
                } else {
                    "revoke"
                };
                view = self.project_review(store, &r, verb, &view.revision).await?;
            }
            _ => return Err(stale()),
        }
        if arm
            && r.failure
                .as_ref()
                .is_some_and(|f| f.effect != EffectStatus::Unknown)
        {
            let binding = store.host.bind_execution(&store.principal)?;
            let wait = Wait {
                permission: view.revision.clone(),
                ..wait
            };
            view.revision = wait.ticket();
            slots.insert(key.clone(), wait.clone());
            let ops = self.clone();
            let store = store.clone();
            let id = id.to_owned();
            let future = async move {
                binding
                    .run(async {
                        let should_resume = tokio::time::timeout(
                            Duration::from_secs(120),
                            ops.wait_ready(&store, &id, &key, &wait),
                        )
                        .await
                        .is_ok_and(|v| v.is_ok());
                        let mut slots = ops.reviews.slots.lock().await;
                        if slots.get(&key) != Some(&wait) {
                            return;
                        }
                        slots.remove(&key);
                        drop(slots);
                        if should_resume {
                            let _ = ops
                                .resume(
                                    &store,
                                    &id,
                                    AgentResumeRequest {
                                        session_id: wait.session,
                                        expected_revision: wait.revision,
                                        request_id: wait.nonce,
                                    },
                                )
                                .await;
                        }
                    })
                    .await;
            };
            tokio::spawn(
                agistack_harness::runtime::approval_broker::inherit_approval_scope(future),
            );
            view.state = State::Waiting;
        }
        r.desktop_review = Some(view);
        Ok(r)
    }

    async fn wait_ready(
        &self,
        store: &Store,
        id: &str,
        key: &str,
        wait: &Wait,
    ) -> RuntimeResult<()> {
        let mut delay = 150;
        loop {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            delay = (delay * 2).min(2500);
            if self.reviews.slots.lock().await.get(key) != Some(wait) {
                return Err(stale());
            }
            let r = self.query(store, &wait.session, id).await?;
            if !wait.owns(store, &r) || r.successor_id.is_some() {
                return Err(stale());
            }
            let view = self.project_review(store, &r, "preview", "").await?;
            if view.revision != wait.permission {
                return Err(stale());
            }
            match view.state {
                State::System if view.system_permission == wait.system => continue,
                State::Allowed
                    if r.failure.as_ref().is_some_and(|f| {
                        f.effect != EffectStatus::Unknown
                            && f.actions.contains(&RecoveryAction::Resume)
                    }) =>
                {
                    return Ok(())
                }
                _ => return Err(stale()),
            }
        }
    }
}
