use super::{Arc, FenceContext, chat, markdown, markdown_source, text};
use std::sync::{OnceLock, Weak};

type Candidate = (Arc<chat::Item>, Option<FenceContext>);

struct Row {
    candidate: Candidate,
    definitions: Arc<OnceLock<markdown::ReferenceDefinitions>>,
}

/// Rows that may define Markdown links for this loaded portion of one reply.
/// Keep the row identities cheap to compare on the event loop and extract
/// definitions on the same worker that parses the requesting row.
pub(in crate::app::chat_ui) struct ReferenceRows {
    rows: Vec<Row>,
    definitions: OnceLock<Arc<markdown::ReferenceDefinitions>>,
}

impl ReferenceRows {
    pub(in crate::app::chat_ui) fn reuse(
        candidates: Vec<Candidate>,
        previous: Option<&Arc<Self>>,
    ) -> Option<Arc<Self>> {
        if candidates.is_empty() {
            return None;
        }
        if let Some(previous) = previous
            && previous.rows.len() == candidates.len()
            && previous
                .rows
                .iter()
                .zip(&candidates)
                .all(|(row, candidate)| row.matches(candidate))
        {
            return Some(previous.clone());
        }
        let rows = candidates
            .into_iter()
            .map(|candidate| {
                let definitions = previous
                    .and_then(|previous| previous.rows.iter().find(|row| row.matches(&candidate)))
                    .map_or_else(Arc::default, |row| row.definitions.clone());
                Row {
                    candidate,
                    definitions,
                }
            })
            .collect();
        Some(Arc::new(Self {
            rows,
            definitions: OnceLock::new(),
        }))
    }

    pub(in crate::app::chat_ui) fn matches(
        cached: Option<&Weak<Self>>,
        current: Option<&Arc<Self>>,
    ) -> bool {
        match (cached, current) {
            (None, None) => true,
            (Some(cached), Some(current)) => std::ptr::eq(cached.as_ptr(), Arc::as_ptr(current)),
            _ => false,
        }
    }

    pub(in crate::app::chat_ui) fn definitions(&self) -> Arc<markdown::ReferenceDefinitions> {
        self.definitions
            .get_or_init(|| {
                let mut definitions = markdown::ReferenceDefinitions::default();
                for row in &self.rows {
                    definitions.extend(row.definitions.get_or_init(|| row.scan()));
                }
                Arc::new(definitions)
            })
            .clone()
    }
}

impl Row {
    fn matches(&self, (item, fence): &Candidate) -> bool {
        Arc::ptr_eq(&self.candidate.0, item) && self.candidate.1 == *fence
    }

    fn scan(&self) -> markdown::ReferenceDefinitions {
        let (item, fence) = &self.candidate;
        let (body, ..) = text(item).expect("a Markdown row holds only text");
        let fenced = fence.map(|fence| fence.rewrite(body).0);
        let normalized =
            markdown_source::Source::default().advance(fenced.as_deref().unwrap_or(body), false);
        let (markdown_source::Step::Append(text) | markdown_source::Step::Restart(text)) =
            normalized;
        markdown::ReferenceDefinitions::scan(&text)
    }
}
