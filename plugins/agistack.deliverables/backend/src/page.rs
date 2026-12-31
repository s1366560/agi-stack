//! Forward cursors count the consumed prefix. Backward cursors are exclusive
//! upper bounds, so subsequent appends cannot move previously returned items.
use agistack_deliverables_contracts::{DeliverableDto, DeliverablePage};

pub(super) struct Page {
    total: usize,
    cursor: usize,
    newest: bool,
    remaining: usize,
    bytes: usize,
    items: Vec<DeliverableDto>,
}

impl Page {
    pub(super) fn new(
        total: usize,
        cursor: Option<&str>,
        limit: Option<&str>,
        newest: bool,
    ) -> Option<Self> {
        let start = if newest { total } else { 0 };
        let cursor = cursor.map_or(Ok(start), str::parse::<usize>).ok()?;
        let limit = limit.unwrap_or("64").parse::<usize>().ok()?;
        (cursor <= total && (1..=64).contains(&limit)).then(|| Self {
            total,
            cursor,
            newest,
            remaining: limit,
            bytes: 0,
            items: Vec::new(),
        })
    }

    pub(super) fn index(&self) -> Option<usize> {
        if self.remaining == 0 {
            None
        } else if self.newest {
            self.cursor.checked_sub(1)
        } else {
            (self.cursor < self.total).then_some(self.cursor)
        }
    }

    pub(super) fn push(&mut self, item: DeliverableDto) -> bool {
        self.bytes += serde_json::json!(item).to_string().len();
        if self.bytes > 320 * 1024 {
            return false;
        }
        self.items.push(item);
        self.remaining -= 1;
        if self.newest {
            self.cursor -= 1;
        } else {
            self.cursor += 1;
        }
        true
    }

    pub(super) fn finish(self) -> DeliverablePage {
        let end = if self.newest { 0 } else { self.total };
        DeliverablePage {
            items: self.items,
            next_cursor: (self.cursor != end).then_some(self.cursor),
            newest: self.newest.then_some(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(total: usize, cursor: Option<&str>, newest: bool) -> DeliverablePage {
        let mut page = Page::new(total, cursor, Some("2"), newest).unwrap();
        while let Some(i) = page.index() {
            assert!(page.push(DeliverableDto {
                id: i.to_string(),
                session_id: "s".into(),
                kind: "report".into(),
                title: "Report".into(),
                content: "".into(),
                path: None,
                attachment: None,
                created_at_ms: 0,
            }));
        }
        page.finish()
    }

    #[test]
    fn newest_first_is_stable_across_appends_without_changing_forward_reads() {
        let first = read(3, None, true);
        assert_eq!(first.items[0].id, "2");
        assert_eq!(first.items[1].id, "1");
        assert_eq!(first.next_cursor, Some(1));
        let rest = read(5, Some("1"), true);
        assert_eq!(rest.items.len(), 1);
        assert_eq!(rest.items[0].id, "0");
        assert_eq!(rest.next_cursor, None);
        assert_eq!(read(0, None, true).next_cursor, None);
        assert_eq!(read(3, None, false).next_cursor, Some(2));
        assert_eq!(read(3, Some("2"), false).items[0].id, "2");
        assert!(Page::new(3, Some("4"), None, true).is_none());
        assert!(Page::new(3, None, Some("0"), false).is_none());
    }
}
