use std::{collections::HashMap, time::Duration};

use tokio::time::Instant;

use super::{ApprovalUpdate, Delivery, Target};

#[derive(Clone, Copy)]
pub(super) struct Window {
    pub(super) slide: Duration,
    pub(super) limit: Duration,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            slide: Duration::from_millis(400),
            limit: Duration::from_millis(1_200),
        }
    }
}

#[derive(Default)]
pub(super) struct Batches {
    next: u64,
    pub(super) window: Window,
    pub(super) entries: HashMap<String, Batch>,
}

pub(super) struct Batch {
    pub(super) id: u64,
    limit: Instant,
    pub(super) deadline: Instant,
    pub(super) deliveries: Vec<Delivery>,
}

impl Batch {
    pub(super) fn target(&self) -> &Target {
        &self.deliveries[0].target
    }

    pub(super) fn update(self) -> ApprovalUpdate {
        ApprovalUpdate::merge(self.deliveries.into_iter().map(|delivery| delivery.update))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Flush {
    pub(super) id: u64,
    pub(super) immediate: bool,
}

impl Batches {
    pub(super) fn stage(
        &mut self,
        tape: &str,
        deliveries: impl IntoIterator<Item = Delivery>,
        remaining: usize,
        now: Instant,
    ) -> Option<Flush> {
        let mut deliveries = deliveries
            .into_iter()
            .filter(|delivery| delivery.update.follow_up)
            .peekable();
        let mut created = false;
        let entry = if deliveries.peek().is_some() {
            self.entries.entry(tape.to_owned()).or_insert_with(|| {
                created = true;
                self.next += 1;
                Batch {
                    id: self.next,
                    limit: now + self.window.limit,
                    deadline: now + self.window.slide.min(self.window.limit),
                    deliveries: Vec::new(),
                }
            })
        } else {
            self.entries.get_mut(tape)?
        };
        if deliveries.peek().is_some() {
            entry.deliveries.extend(deliveries);
            entry.deadline = (now + self.window.slide).min(entry.limit);
        }
        if remaining == 0 || entry.deadline <= now {
            Some(Flush {
                id: entry.id,
                immediate: true,
            })
        } else {
            created.then_some(Flush {
                id: entry.id,
                immediate: false,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Weak};

    use cortana_core::{InMemoryTapeStore, Tape};
    use serde_json::json;

    use super::*;
    use crate::approvals::{ResultData, RunSource, put_images};

    fn delivery(tape: &Tape, id: &str, note: Option<&str>) -> Delivery {
        let update = ApprovalUpdate::new(
            id.into(),
            "fixture",
            ResultData {
                approved: note.is_none(),
                owner_note: note.map(str::to_owned),
                output: "done".into(),
                is_error: note.is_some(),
            },
            tape,
        );
        Delivery {
            target: Target {
                app: Weak::new(),
                conversation: "desktop".into(),
                thread: tape.name().into(),
                reply_to: None,
            },
            source: RunSource::Turn("turn".into()),
            update,
        }
    }

    #[test]
    fn deadline_slides_until_the_cap_or_the_last_approval() {
        let tape = Tape::new("desktop", Arc::new(InMemoryTapeStore::default()));
        let window = Window {
            slide: Duration::from_millis(4),
            limit: Duration::from_millis(12),
        };
        let mut batches = Batches {
            window,
            ..Default::default()
        };
        let start = Instant::now();
        let flush = batches
            .stage(tape.name(), [delivery(&tape, "only", None)], 0, start)
            .unwrap();
        assert!(flush.immediate);
        batches.entries.clear();

        let flush = batches
            .stage(tape.name(), [delivery(&tape, "one", None)], 7, start)
            .unwrap();
        assert!(!flush.immediate);
        for (ms, deadline) in [(3, 7), (6, 10), (9, 12), (11, 12)] {
            assert!(
                batches
                    .stage(
                        tape.name(),
                        [delivery(&tape, "mid", None)],
                        2,
                        start + Duration::from_millis(ms)
                    )
                    .is_none()
            );
            assert_eq!(
                batches.entries[tape.name()].deadline,
                start + Duration::from_millis(deadline)
            );
        }

        let dismiss = {
            let mut item = delivery(&tape, "silent", None);
            item.update.follow_up = false;
            item
        };
        let flush = batches
            .stage(tape.name(), [dismiss], 0, start + Duration::from_millis(11))
            .unwrap();
        assert!(flush.immediate);
        assert_eq!(batches.entries[tape.name()].deliveries.len(), 5);
    }

    #[test]
    fn a_batch_keeps_all_ids_notes_and_images_in_order() {
        let tape = Tape::new("desktop", Arc::new(InMemoryTapeStore::default()));
        let mut first = delivery(&tape, "one", Some("First note"));
        let mut second = delivery(&tape, "two", Some("Second note"));
        let file = json!({"file":"one.png","mime_type":"image/png"});
        let mcp_a = json!({"file":"two.png","mime_type":"image/png"});
        let mcp_b = json!({"file":"three.png","mime_type":"image/png"});
        put_images(
            &mut first.update.meta,
            vec![file.clone()],
            vec![mcp_a.clone()],
        );
        put_images(&mut second.update.meta, Vec::new(), vec![mcp_b.clone()]);
        let merged = ApprovalUpdate::merge([first.update, second.update].into_iter());
        assert_eq!(merged.id, "one");
        assert!(merged.text.starts_with("[Approval update: one]"));
        assert!(merged.text.contains("\n\n[Approval update: two]"));
        assert_eq!(merged.meta["source"], "approval");
        assert_eq!(merged.meta["approval_id"], "one");
        assert_eq!(merged.meta["approval_ids"], json!(["one", "two"]));
        assert_eq!(merged.meta["owner_note"], "First note\nSecond note");
        assert_eq!(merged.meta["file_image"], file);
        assert_eq!(merged.meta["file_images"], json!([file]));
        assert_eq!(merged.meta["mcp_images"], json!([mcp_a, mcp_b]));
    }
}
