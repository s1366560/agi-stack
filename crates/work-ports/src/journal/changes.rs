//! Local commit notifications are hints. Always compare revisions around the
//! wait, since remote writers and previous releases cannot signal this pool.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::Notify;

type Key = (String, String);

#[derive(Default)]
pub(super) struct Changes(Mutex<BTreeMap<Key, Weak<Notify>>>);

impl Changes {
    pub(super) fn listen(&self, tenant: &str, user: &str) -> Arc<Notify> {
        let mut table = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        table.retain(|_, listener| listener.strong_count() > 0);
        let entry = table.entry((tenant.into(), user.into())).or_default();
        if let Some(listener) = entry.upgrade() {
            return listener;
        }
        let listener = Arc::new(Notify::new());
        *entry = Arc::downgrade(&listener);
        listener
    }

    pub(super) fn publish(&self, tenant: &str, user: &str) {
        let table = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some(listener) = table
            .get(&(tenant.into(), user.into()))
            .and_then(Weak::upgrade)
        {
            listener.notify_waiters();
        }
    }
}

#[test]
fn long_poll_is_bound_to_the_owner_and_subscribers_do_not_leak() {
    let changes = Changes::default();
    let first = changes.listen("t", "user");
    let next = changes.listen("t", "user");
    assert!(Arc::ptr_eq(&first, &next));
    assert!(!Arc::ptr_eq(&first, &changes.listen("t", "other")));
    assert!(!Arc::ptr_eq(&first, &changes.listen("other", "user")));
    let old = Arc::downgrade(&first);
    drop((first, next));
    assert!(old.upgrade().is_none());
    let _new = changes.listen("tenant", "user");
    assert_eq!(changes.0.lock().unwrap().len(), 1);
}
