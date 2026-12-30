//! A native start can be awaiting its first ID when a stop arrives. Count
//! in-flight transitions separately from active resources so an empty active
//! list cannot be mistaken for a completed stop.

use std::sync::{Arc, Mutex};

use super::{OpenskyInner, OpenskyState};

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) enum Resource {
    Recording,
    Browser,
}

pub(super) struct Transition {
    state: Arc<Mutex<OpenskyInner>>,
    key: (String, Resource),
}

impl Drop for Transition {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = st.resource_calls.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                st.resource_calls.remove(&self.key);
            }
        }
    }
}

impl OpenskyState {
    pub(crate) fn begin_transition(&self, tenant: &str, resource: Resource) -> (u64, impl Drop) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let guard = self.track_transition(&mut st, tenant, resource);
        (st.cancel_epoch, guard)
    }

    pub(super) fn track_transition(
        &self,
        st: &mut OpenskyInner,
        tenant: &str,
        resource: Resource,
    ) -> Transition {
        let key = (tenant.to_owned(), resource);
        *st.resource_calls.entry(key.clone()).or_default() += 1;
        Transition {
            state: Arc::clone(&self.inner),
            key,
        }
    }
}
