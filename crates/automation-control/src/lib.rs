//! Admission is closed synchronously before any wait. Receipts are observations,
//! never authority. The owner rechecks authorization on every control request.
pub use agistack_contracts::automation::{AutomationReceipt, AutomationRequest, AutomationStatus};
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

mod device;
pub use device::{Confirmation, Device, Drain, NativeTicket};
mod implementation;
mod latch;

pub type Actor = (String, String);

pub struct Control {
    peers: device::Drains,
    latch: latch::Latch,
    state: Mutex<State>,
    in_flight: Arc<RwLock<()>>,
}

struct State {
    receipt: AutomationReceipt,
    owner: Option<String>,
    last: Option<(Actor, AutomationRequest)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Replaced,
    Conflict,
    Forbidden,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor() -> Actor {
        ("tenant".into(), "a".into())
    }

    fn change(control: &Control, pause: bool) -> AutomationRequest {
        let state = control.status(&actor(), true);
        AutomationRequest {
            target_id: state.target_id,
            expected_revision: state.revision,
            operation_id: uuid::Uuid::new_v4().to_string(),
            pause,
        }
    }

    #[tokio::test]
    async fn takeover_fences_before_drain_and_never_replays_a_waiting_call() {
        let control = Control::new(true);
        let old = control.ticket().unwrap();
        let running = control.admit(old).unwrap();
        let command = change(&control, true);
        let pause = control.apply(actor(), command.clone(), || async { true });
        tokio::pin!(pause);
        tokio::select! {
            biased;
            _ = &mut pause => panic!("confirmed before drain"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(control.admit(old).is_none());
        assert_eq!(
            control.status(&actor(), true).status,
            AutomationStatus::Pausing
        );
        drop(running);
        let result = pause.await.unwrap();
        assert_eq!(result.status, AutomationStatus::Paused);
        assert_eq!(
            result,
            control
                .apply(actor(), command.clone(), || async { false })
                .await
                .unwrap()
        );
        assert_eq!(
            control
                .apply(
                    ("other".into(), "a".into()),
                    change(&control, false),
                    || async { true }
                )
                .await,
            Err(Refusal::Forbidden)
        );
        let resume = change(&control, false);
        assert_eq!(
            control
                .apply(actor(), resume, || async { true })
                .await
                .unwrap()
                .status,
            AutomationStatus::Running
        );
        assert!(control.admit(old).is_none());
        assert!(control.admit(control.ticket().unwrap()).is_some());
        assert_eq!(
            control.apply(actor(), command, || async { true }).await,
            Err(Refusal::Conflict)
        );
    }

    #[tokio::test]
    async fn missing_cleanup_confirmation_cannot_be_resumed_until_rechecked() {
        let control = Control::new(false);
        let other = Control::new(false);
        assert_eq!(
            control
                .apply(actor(), change(&other, true), || async { true })
                .await,
            Err(Refusal::Replaced)
        );
        assert_eq!(
            control
                .apply(actor(), change(&control, true), || async { false })
                .await
                .unwrap()
                .status,
            AutomationStatus::Unconfirmed
        );
        assert!(control.ticket().is_none());
        assert_eq!(
            control
                .apply(actor(), change(&control, false), || async { true })
                .await,
            Err(Refusal::Conflict)
        );
        assert_eq!(
            control
                .apply(actor(), change(&control, true), || async { true })
                .await
                .unwrap()
                .status,
            AutomationStatus::Paused
        );
    }
}

#[cfg(test)]
mod restart_tests;
