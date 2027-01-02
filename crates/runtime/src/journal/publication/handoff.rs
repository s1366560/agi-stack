//! A service adapter and a guest resource have different factory lifetimes.
//! Preserve the last publication witnessed by this kernel when crossing that
//! boundary. A different storage attachment or process has no such evidence.
use super::*;
use std::{collections::BTreeMap, sync::Weak};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Worker {
    Service,
    Guest,
}

struct Witness<T: ?Sized> {
    storage: Weak<T>,
    worker: Worker,
    publication: JournalPublication,
}
type Key = (String, Option<String>);
type Records = BTreeMap<Key, Witness<dyn ScopedJournalPort>>;

#[derive(Default, Clone)]
pub(crate) struct Handoffs(Arc<RwLock<Records>>);

fn remember<T: ?Sized>(
    records: &mut BTreeMap<Key, Witness<T>>,
    storage: &Arc<T>,
    worker: Worker,
    project: Option<String>,
    publication: &JournalPublication,
) {
    let key = (publication.namespace.clone(), project);
    if records.get(&key).is_some_and(|old| {
        old.storage.ptr_eq(&Arc::downgrade(storage))
            && old.publication.revision > publication.revision
    }) {
        return;
    }
    records.insert(
        key,
        Witness {
            storage: Arc::downgrade(storage),
            worker,
            publication: publication.clone(),
        },
    );
}
fn accepts<T: ?Sized>(
    records: &BTreeMap<Key, Witness<T>>,
    storage: &Arc<T>,
    worker: Worker,
    project: Option<String>,
    published: &JournalPublication,
) -> bool {
    records
        .get(&(published.namespace.clone(), project))
        .is_some_and(|previous| {
            previous.worker != worker
                && previous.storage.ptr_eq(&Arc::downgrade(storage))
                && previous.publication == *published
        })
}

impl ScopedJournal {
    fn handoff(&self, code: &str) -> Option<(&Handoffs, Worker, Option<String>)> {
        let Policy::Host {
            host,
            principal: None,
            ..
        } = &self.policy
        else {
            return None;
        };
        if host.policy_artifact() != Some(code) || !host.is_current() {
            return None;
        }
        let worker = if host.has_stream_policy() {
            Worker::Service
        } else if host.owns_journal_worker() {
            Worker::Guest
        } else {
            return None;
        };
        Some((
            &host.kernel.journal.handoffs,
            worker,
            host.kernel.journal_project_id(),
        ))
    }

    pub(super) fn remember_publication(
        &self,
        code: &str,
        ticket: JournalPublication,
    ) -> JournalPublication {
        if let Some((cache, worker, project)) = self.handoff(code) {
            if let Ok(mut records) = cache.0.write() {
                remember(&mut records, &self.port, worker, project, &ticket);
            }
        }
        ticket
    }

    pub(super) fn witnessed_handoff(
        &self,
        code: &str,
        published: Option<&JournalPublication>,
    ) -> bool {
        let (Some((cache, worker, project)), Some(published)) = (self.handoff(code), published)
        else {
            return false;
        };
        cache
            .0
            .read()
            .is_ok_and(|records| accepts(&records, &self.port, worker, project, published))
    }
}

#[test]
fn only_the_same_kernel_project_store_and_previous_generation_can_transfer_a_worker() {
    let store = Arc::new(1_u8);
    let mut cache = BTreeMap::new();
    let project = Some("project".to_string());
    let old = JournalPublication {
        namespace: "demo:publication".into(),
        revision: 1,
        code: "one".into(),
    };
    let new = JournalPublication {
        revision: 2,
        code: "two".into(),
        ..old.clone()
    };
    let permits = |cache: &BTreeMap<_, _>, worker, ticket| {
        accepts(cache, &store, worker, project.clone(), ticket)
    };
    assert!(!permits(&cache, Worker::Guest, &old));
    remember(&mut cache, &store, Worker::Service, project.clone(), &old);
    assert!(permits(&cache, Worker::Guest, &old));
    assert!(!permits(&cache, Worker::Service, &old));
    assert!(!permits(&cache, Worker::Guest, &new));
    assert!(!accepts(
        &cache,
        &Arc::new(1_u8),
        Worker::Guest,
        project.clone(),
        &old
    ));
    assert!(!accepts(&cache, &store, Worker::Guest, None, &old));
    let stale = JournalPublication {
        revision: 2,
        ..old.clone()
    };
    assert!(!permits(&cache, Worker::Guest, &stale));
    remember(&mut cache, &store, Worker::Guest, project.clone(), &new);
    remember(&mut cache, &store, Worker::Service, project.clone(), &old);
    assert!(permits(&cache, Worker::Service, &new));
    assert!(!permits(&cache, Worker::Guest, &old));
}
