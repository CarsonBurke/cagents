//! Literal user text prepared by the existing admitted transcript worker.
use super::*;
#[cfg(test)]
pub(super) use cagents_ui_transcript::chat_ui::prompt_text::{NOTICE_CHARS, NOTICE_LINES};
pub(super) use cagents_ui_transcript::chat_ui::prompt_text::{
    Prepared, PreviewPolicy, QUEUE_PREVIEW_BYTES, preview, queue_preview, quote_index, quote_part,
    quote_path,
};
pub struct QueuePreview {
    pub(super) source: Arc<LocalSource>,
    pub(super) preview: Arc<str>,
}
#[derive(Default)]
pub(super) struct ProviderQueue {
    snapshot: std::sync::Weak<Snapshot>,
    sources: HashMap<String, Arc<QueuePreview>>,
}
impl ProviderQueue {
    pub(super) fn get(&mut self, snapshot: &Arc<Snapshot>, id: &str) -> Option<Arc<QueuePreview>> {
        if self.snapshot.as_ptr() != Arc::as_ptr(snapshot) {
            if snapshot.queued_messages.len() > chat::QueuedMessage::LIMIT {
                self.clear();
                self.snapshot = Arc::downgrade(snapshot);
                return None;
            }
            self.sources.retain(|id, _| {
                snapshot
                    .queued_messages
                    .iter()
                    .take(chat::QueuedMessage::LIMIT)
                    .any(|message| &message.id == id)
            });
            let mut seen = HashSet::new();
            for message in snapshot
                .queued_messages
                .iter()
                .take(chat::QueuedMessage::LIMIT)
            {
                // The provider's public queue constructor bounds both fields.
                // Refuse malformed oversized descriptors rather than cloning
                // an arbitrary raw transcript on the UI thread.
                if message.id.len() > 256 {
                    continue;
                }
                if !seen.insert(message.id.as_str()) {
                    self.sources.remove(&message.id);
                    continue;
                }
                if message.text.len()
                    > chat::QueuedMessage::PREVIEW_BYTES + chat::QueuedMessage::CUT.len()
                {
                    self.sources.remove(&message.id);
                    continue;
                }
                if self
                    .sources
                    .get(&message.id)
                    .is_some_and(|previous| previous.source.text() == message.text)
                {
                    continue;
                }
                self.sources.insert(
                    message.id.clone(),
                    Arc::new(QueuePreview {
                        source: LocalSource::new(message.text.clone()),
                        preview: queue_preview(&message.text).into(),
                    }),
                );
            }
            self.snapshot = Arc::downgrade(snapshot);
        }
        self.sources.get(id).cloned()
    }
    pub(super) fn clear(&mut self) {
        self.sources.clear();
        self.snapshot = Default::default();
    }
}

/// Canonical local input, created once at submission and never provider history.
pub struct LocalSource {
    pub(super) id: u64,
    text: String,
    pub(super) lease: Mutex<Option<Arc<preparation::Lease>>>,
    #[cfg(test)]
    pub(super) disposed: Mutex<Option<std::sync::mpsc::Sender<(std::thread::ThreadId, usize)>>>,
}
impl LocalSource {
    pub(super) fn new(text: String) -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            text,
            lease: Mutex::default(),
            #[cfg(test)]
            disposed: Mutex::default(),
        })
    }
    pub(super) fn text(&self) -> &str {
        &self.text
    }
    pub(super) fn allocation(&self) -> usize {
        self.text
            .capacity()
            .saturating_add(std::mem::size_of::<Self>())
    }
}
impl Drop for LocalSource {
    fn drop(&mut self) {
        preparation::retire_local_text(preparation::RawLocal {
            text: std::mem::take(&mut self.text),
            lease: self
                .lease
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
            #[cfg(test)]
            disposed: self
                .disposed
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
        });
    }
}

/// A message of the reader's that this window holds until its conversation
/// has it: what was written, how it is drawn meanwhile, and the files it
/// carries.
pub(super) struct LocalPrompt {
    pub(super) source: Arc<LocalSource>,
    pub(super) presentation: LocalPresentation,
    pub(super) attachments: Vec<Attachment>,
}
impl LocalPrompt {
    pub(super) fn new(text: String, attachments: Vec<Attachment>) -> Self {
        Self {
            source: LocalSource::new(text),
            presentation: LocalPresentation::default(),
            attachments,
        }
    }
    pub(super) fn text(&self) -> &str {
        self.source.text()
    }
}

#[derive(Default)]
pub(super) struct LocalPresentation {
    pub(super) prepared: Option<Box<Prepared>>,
    pub(super) flow: flow_layout::Cache,
    pub(super) revision: u64,
}
impl Drop for LocalPresentation {
    fn drop(&mut self) {
        if let Some(prepared) = self.prepared.take() {
            preparation::retire_prompt(prepared);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_queue_previews_keep_meaningful_text_after_whitespace_and_files_only_empty() {
        let body = format!("{}meaningful next task λ\r\n", " \t\r\n".repeat(4096));
        assert_eq!(queue_preview(&body), "meaningful next task λ");
        assert_eq!(queue_preview(&" \r\n\t".repeat(4096)), "");
        assert!(queue_preview(&"λ".repeat(4096)).len() <= QUEUE_PREVIEW_BYTES);
        let message = chat::QueuedMessage::new(
            "queue-id".into(),
            format!("{}provider task λ", " ".repeat(4096)),
        );
        let mut snapshot = Arc::new(Snapshot::default());
        Arc::make_mut(&mut snapshot).queued_messages.push(message);
        let mut cache = ProviderQueue::default();
        let previous = cache.get(&snapshot, "queue-id").unwrap();
        assert_eq!(&*previous.preview, "provider task λ");
        let mut appended = (*snapshot).clone();
        appended.generation += 1;
        appended.busy = !appended.busy;
        let appended = Arc::new(appended);
        assert!(
            Arc::ptr_eq(&previous, &cache.get(&appended, "queue-id").unwrap()),
            "unrelated publications preserve exact immutable queue authority"
        );
        let mut changed = (*appended).clone();
        changed.queued_messages[0].text = "same id, rewritten source".into();
        let changed = Arc::new(changed);
        assert!(!Arc::ptr_eq(
            &previous,
            &cache.get(&changed, "queue-id").unwrap()
        ));
        let removed = Arc::new(Snapshot::default());
        assert!(cache.get(&removed, "queue-id").is_none());
    }

    #[test]
    fn provider_queue_refuses_duplicate_oversized_and_over_limit_source_authority() {
        let valid = chat::QueuedMessage::new("same".into(), "valid exact source".into());
        let mut oversized = valid.clone();
        oversized.text = "x".repeat(chat::QueuedMessage::PREVIEW_BYTES + 128);
        for messages in [
            vec![oversized.clone(), valid.clone()],
            vec![valid.clone(), oversized],
            vec![valid.clone(), valid.clone()],
        ] {
            let snapshot = Arc::new(Snapshot {
                queued_messages: messages,
                ..Snapshot::default()
            });
            assert!(
                ProviderQueue::default().get(&snapshot, "same").is_none(),
                "duplicate IDs cannot bind a record to a different raw source"
            );
        }
        let mut oversized_id = valid.clone();
        oversized_id.id = "id".repeat(100_000);
        let snapshot = Arc::new(Snapshot {
            queued_messages: vec![oversized_id],
            ..Snapshot::default()
        });
        assert!(ProviderQueue::default().get(&snapshot, "same").is_none());
        let messages = (0..=chat::QueuedMessage::LIMIT)
            .map(|index| chat::QueuedMessage::new(format!("message-{index}"), "source".into()))
            .collect();
        let snapshot = Arc::new(Snapshot {
            queued_messages: messages,
            ..Snapshot::default()
        });
        assert!(
            ProviderQueue::default()
                .get(&snapshot, "message-0")
                .is_none(),
            "malformed queue length cannot bypass aggregate source limits"
        );
    }
}
