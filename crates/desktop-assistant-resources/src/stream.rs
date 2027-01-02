//! Bounded, tenant-filtered activity pages. A fresh or lagged reader receives
//! its own status snapshot instead of previously captured desktop data.
use crate::plugin::{OpenskyState, TenantSseEnvelope};
use agistack_opensky_contracts::OpenskyStreamEvent;
use serde_json::{json, Value};
use std::{collections::VecDeque, sync::Mutex};

const MAX_ROWS: usize = 256;
const MAX_PAGE: usize = 32;

#[derive(Default)]
pub(crate) struct Frames(Mutex<(u64, VecDeque<(u64, TenantSseEnvelope)>)>);
impl Frames {
    pub(crate) fn push(&self, event: TenantSseEnvelope) {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (next, rows) = &mut *guard;
        *next = next.saturating_add(1);
        if rows.len() == MAX_ROWS {
            rows.pop_front();
        }
        rows.push_back((*next, event));
    }
    fn page(
        &self,
        tenant: &str,
        after: Option<u64>,
    ) -> (u64, Option<Vec<(u64, TenantSseEnvelope)>>) {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (last, rows) = &*guard;
        let Some(after) =
            after.filter(|&v| v <= *last && v >= last.saturating_sub(rows.len() as u64))
        else {
            return (*last, None);
        };
        let visible = rows
            .iter()
            .filter(|(seq, e)| *seq > after && e.tenant_id.as_deref().is_none_or(|t| t == tenant))
            .take(MAX_PAGE)
            .cloned()
            .collect::<Vec<_>>();
        let cursor = visible.last().map(|r| r.0).unwrap_or(*last);
        (cursor, Some(visible))
    }
}

impl OpenskyState {
    pub(crate) fn frame_page(&self, tenant: &str, after: Option<u64>) -> Value {
        let (cursor, page) = self.frames.page(tenant, after);
        let status = || OpenskyStreamEvent::Status {
            status: self.status_snapshot_for_tenant(tenant),
        };
        let rows = match page {
            None => vec![json!({"seq":cursor,"event":status()})],
            Some(rows) => rows
                .into_iter()
                .map(|(seq, item)| {
                    let event = match (item.tenant_id, item.event) {
                        (None, OpenskyStreamEvent::Status { .. }) => status(),
                        (_, e) => e,
                    };
                    json!({"seq":seq,"event":event})
                })
                .collect(),
        };
        json!({"cursor":cursor,"events":rows})
    }
}

#[cfg(any(feature = "legacy", test))]
pub(crate) mod legacy;

#[cfg(test)]
mod tests {
    use super::*;
    fn note(tenant: &str, timestamp_ms: u64) -> TenantSseEnvelope {
        TenantSseEnvelope {
            tenant_id: Some(tenant.into()),
            event: OpenskyStreamEvent::Note {
                text: "tenant note".into(),
                timestamp_ms,
            },
        }
    }
    #[test]
    fn pages_only_expose_this_tenant_and_resynchronize_stale_cursors() {
        let frames = Frames::default();
        frames.push(note("other", 0));
        assert!(frames.page("mine", None).1.is_none());
        let (cursor, rows) = frames.page("mine", Some(0));
        assert_eq!(cursor, 1);
        assert!(rows.unwrap().is_empty());
        for n in 1..=MAX_ROWS + 1 {
            let tenant = if n.is_multiple_of(2) { "mine" } else { "other" };
            frames.push(note(tenant, n as u64));
        }
        assert!(frames.page("mine", Some(0)).1.is_none());
        assert!(frames.page("mine", Some(u64::MAX)).1.is_none());
        let (cursor, rows) = frames.page("mine", Some(2));
        let rows = rows.unwrap();
        assert_eq!(rows.len(), MAX_PAGE);
        assert!(rows
            .iter()
            .all(|(_, e)| e.tenant_id.as_deref() == Some("mine")));
        assert_eq!(cursor, rows.last().unwrap().0);
        assert!(frames.page("mine", Some(cursor)).1.unwrap()[0].0 > cursor);
    }
}
