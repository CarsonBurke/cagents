//! Notification context derived from one decoded provider frame.

pub use cagents::chat::notification::Preview;

use super::{Event, Snapshot};
use crate::notifications::{Content, Kind, presentation};

fn retain_error(text: &str) -> String {
    const MAX_ERROR_BYTES: usize = 8192;
    text[..text.floor_char_boundary(text.len().min(MAX_ERROR_BYTES))].to_owned()
}

/// Bounded source metadata captured under the model lock; projection and
/// formatting run after releasing it, independently of transcript storage.
pub(crate) struct FrameContext {
    session_id: Option<String>,
    conversation: String,
    error: String,
    preview: Preview,
}
impl FrameContext {
    pub fn capture(state: &Snapshot) -> Self {
        Self {
            session_id: state.session_id.clone(),
            conversation: presentation::title(state.title.as_deref().unwrap_or_default()),
            error: retain_error(state.error.as_deref().unwrap_or_default()),
            preview: state.notification_preview.as_ref().clone(),
        }
    }
    fn content(&self, kind: Kind) -> Content {
        self.preview
            .outcome_content(Some(&self.conversation), Some(&self.error), kind)
    }
    /// Keep the authoritative event order; enrich only the first 64 outcomes of
    /// a pathological frame, with remaining evidence still metadata-only.
    pub fn project(mut self, events: &[Event]) -> std::collections::VecDeque<Content> {
        const CONTEXTS: usize = 64;
        fn flush(
            basis: &FrameContext,
            pending: &mut Vec<Kind>,
            out: &mut std::collections::VecDeque<Content>,
        ) {
            out.extend(pending.drain(..).map(|kind| basis.content(kind)));
        }
        let mut pending = Vec::new();
        let mut out = std::collections::VecDeque::new();
        let mut contexts = 0;
        for event in events {
            if matches!(event, Event::TurnStarted | Event::Reset { .. }) {
                flush(&self, &mut pending, &mut out);
                self.preview.observe(event);
                self.error.clear();
                if matches!(event, Event::Reset { .. }) {
                    self.session_id = None;
                    self.conversation.clear();
                }
            } else {
                self.preview.observe(event);
            }
            match event {
                Event::Session { id, title } => {
                    // Mirror Snapshot's naming boundary: identity-only updates
                    // preserve this conversation's provider title, while an
                    // actual session change cannot carry the old name forward.
                    if self.session_id.as_deref() != Some(id.as_str()) {
                        self.conversation =
                            presentation::title(title.as_deref().unwrap_or_default());
                    } else if let Some(title) = title {
                        self.conversation = presentation::title(title);
                    }
                    self.session_id = Some(id.clone());
                }
                Event::ProviderTitleCleared { id } if self.session_id.as_ref() == Some(id) => {
                    self.conversation.clear();
                }
                Event::Error { message, .. } => self.error = retain_error(message),
                Event::TurnFinished { outcome, .. } if contexts < CONTEXTS => {
                    pending.push(*outcome);
                    contexts += 1;
                }
                _ => {}
            }
            // A fatal/cache error cannot discard a final outcome later in
            // this decoded frame. The Actor publishes the same immutable
            // context before returning the original error.
        }
        flush(&self, &mut pending, &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Item, ItemContent, Phase, Role};

    #[test]
    fn immutable_frame_context_preserves_final_excerpt_across_fatal_error_ordering() {
        let final_item = Event::Item(Item {
            id: "answer".into(),
            role: Role::Assistant,
            at: None,
            started_at: None,
            content: ItemContent::Text {
                text: "Exact final response".into(),
                thinking: false,
                phase: Phase::Final,
            },
        });
        let finished = Event::TurnFinished {
            key: Some("turn".into()),
            outcome: Kind::Succeeded,
        };
        let fatal = Event::Error {
            message: "Actual provider failure".into(),
            fatal: true,
        };
        for events in [
            vec![fatal.clone(), final_item.clone(), finished.clone()],
            vec![finished, fatal, final_item],
        ] {
            let contexts = FrameContext::capture(&Snapshot::default()).project(&events);
            assert_eq!(contexts.len(), 1);
            assert_eq!(contexts[0].preview, "Exact final response");
        }
    }

    #[test]
    fn immutable_frame_context_stops_at_turn_boundaries_and_bounds_rich_copies() {
        let state = Snapshot::default();
        let text = |id: &str, text: &str| {
            Event::Item(Item {
                id: id.into(),
                role: Role::Assistant,
                at: None,
                started_at: None,
                content: ItemContent::Text {
                    text: text.into(),
                    thinking: false,
                    phase: Phase::Final,
                },
            })
        };
        let mut events = vec![
            Event::TurnFinished {
                key: Some("old".into()),
                outcome: Kind::Succeeded,
            },
            text("old-answer", "Old `notification_preview` answer"),
            Event::TurnStarted,
            text("new-answer", "New answer"),
            Event::TurnFinished {
                key: Some("new".into()),
                outcome: Kind::Succeeded,
            },
        ];
        let contexts = FrameContext::capture(&state).project(&events);
        assert_eq!(contexts[0].preview, "Old notification_preview answer");
        assert_eq!(contexts[1].preview, "New answer");
        assert!(
            *state.notification_preview == Preview::default(),
            "preprojection must not mutate the resident transcript/model"
        );
        events.extend((0..1000).map(|_| Event::TurnFinished {
            key: None,
            outcome: Kind::Succeeded,
        }));
        assert_eq!(
            FrameContext::capture(&state).project(&events).len(),
            64,
            "extra evidence remains metadata-only with bounded context storage"
        );
    }
}
