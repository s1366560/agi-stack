use super::*;
use AutomationStatus::*;

impl State {
    fn observe(&self, actor: &Actor, allowed: bool) -> AutomationReceipt {
        let mut receipt = self.receipt.clone();
        receipt.can_control = allowed
            && self
                .owner
                .as_ref()
                .is_none_or(|owner| owner == &latch::owner(actor));
        if !allowed || !self.last.as_ref().is_some_and(|(who, _)| who == actor) {
            receipt.operation_id = None;
        }
        receipt
    }
}

impl Control {
    pub fn new(manual: bool) -> Self {
        Self {
            peers: device::Drains::default(),
            latch: latch::Latch::default(),
            state: Mutex::new(State {
                receipt: AutomationReceipt {
                    target_id: uuid::Uuid::new_v4().to_string(),
                    revision: 1,
                    status: Running,
                    operation_id: None,
                    can_control: false,
                    blocked_by_other: false,
                    manual,
                },
                owner: None,
                last: None,
            }),
            in_flight: Arc::default(),
        }
    }

    pub fn status(&self, actor: &Actor, allowed: bool) -> AutomationReceipt {
        self.state
            .lock()
            .expect("automation state")
            .observe(actor, allowed)
    }

    /// Obtain before any asynchronous validation or queueing, once per program.
    pub fn ticket(&self) -> Option<u32> {
        let state = self.state.lock().expect("automation state");
        (state.receipt.status == Running).then_some(state.receipt.revision)
    }

    /// Hold the permit through the final dispatch and its acknowledgement.
    pub fn admit(&self, revision: u32) -> Option<OwnedRwLockReadGuard<()>> {
        let permit = self.in_flight.clone().try_read_owned().ok()?;
        (self.ticket() == Some(revision)).then_some(permit)
    }

    /// The caller must authorize the principal before invoking this method.
    /// A lost HTTP client may drop the future. Keep admission closed in that case.
    pub async fn apply<F, Fut>(
        &self,
        actor: Actor,
        command: AutomationRequest,
        drain: F,
    ) -> Result<AutomationReceipt, Refusal>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let owner_key = latch::owner(&actor);
        let (revision, durable) = {
            let mut state = self.state.lock().expect("automation state");
            if state.receipt.target_id != command.target_id {
                return Err(Refusal::Replaced);
            }
            if state
                .owner
                .as_ref()
                .is_some_and(|owner| owner != &owner_key)
            {
                return Err(Refusal::Forbidden);
            }
            if let Some((who, previous)) = &state.last {
                if previous.operation_id == command.operation_id {
                    return if who == &actor && previous == &command {
                        Ok(state.observe(&actor, true))
                    } else {
                        Err(Refusal::Conflict)
                    };
                }
            }
            if uuid::Uuid::parse_str(&command.operation_id).is_err()
                || state.receipt.revision != command.expected_revision
                || !matches!(
                    (state.receipt.status, command.pause),
                    (Running | Unconfirmed, true) | (Paused, false)
                )
            {
                return Err(Refusal::Conflict);
            }
            let next = state
                .receipt
                .revision
                .checked_add(1)
                .ok_or(Refusal::Conflict)?;
            if !command.pause && self.latch.resume(&owner_key).is_err() {
                state.receipt.status = Unconfirmed;
                return Err(Refusal::Conflict);
            }
            state.receipt.revision = next;
            state.receipt.operation_id = Some(command.operation_id.clone());
            state.last = Some((actor.clone(), command.clone()));
            if !command.pause {
                state.receipt.status = Running;
                state.owner = None;
                return Ok(state.observe(&actor, true));
            }
            state.owner = Some(owner_key.clone());
            state.receipt.status = Pausing;
            (state.receipt.revision, self.latch.close(&owner_key).is_ok())
        };

        let mut pending = PausingGuard {
            control: self,
            revision,
        };
        let confirmed = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let _exclusive = self.in_flight.write().await;
            drain().await
        })
        .await
            == Ok(true);
        pending.settle(confirmed && durable && self.latch.confirm(&owner_key).is_ok());
        Ok(self.status(&actor, true))
    }
}

struct PausingGuard<'a> {
    control: &'a Control,
    revision: u32,
}

impl PausingGuard<'_> {
    fn settle(&mut self, confirmed: bool) {
        let mut state = self.control.state.lock().expect("automation state");
        if state.receipt.revision == self.revision && state.receipt.status == Pausing {
            state.receipt.status = if confirmed { Paused } else { Unconfirmed };
        }
    }
}

impl Drop for PausingGuard<'_> {
    fn drop(&mut self) {
        self.settle(false)
    }
}
