//! A bounded live-turn excerpt, independent of transcript paging.
#[cfg(feature = "host")]
use super::{DeliveryKind, Event, ItemContent, Phase, Role, ToolStatus};
#[cfg(feature = "host")]
use crate::notifications::{Kind, presentation};

#[cfg(feature = "host")]
const RETAINED_BYTES: usize = 8192;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    topic: String,
    id: String,
    text: String,
    final_response: bool,
    /// The last message that arrived whole, in a line. One still arriving is
    /// only in `text`.
    said: String,
    /// The message `said` is, and how much of it had arrived.
    #[cfg(feature = "host")]
    settled: (String, usize),
    fallback: String,
    keep_at_start: bool,
    /// The prompt that began the turn, while only a seal this preview cannot
    /// check would make it a message from another agent rather than the
    /// person's ([`Self::open_frames`]).
    unopened: Option<std::sync::Arc<super::Item>>,
    /// The prompt whose receipt is still being verified, and the label it
    /// earns if verification finds no receipt.
    #[cfg(feature = "host")]
    pending_receipt: Option<(String, String)>,
}

#[cfg(feature = "host")]
impl Preview {
    /// A decoder has just proved this buffered context belongs to the start
    /// in the same step. Consume exactly that reset, then resume normal turn
    /// boundaries; a later acknowledgement must not restore this older copy.
    pub fn at_observed_start(mut self) -> Self {
        self.keep_at_start = true;
        self
    }

    pub fn observe(&mut self, event: &Event) {
        match event {
            Event::TurnStarted if std::mem::take(&mut self.keep_at_start) => {}
            Event::TurnStarted => {
                // Claude emits its actual user item before TurnStarted in the
                // accepted Send step. Preserve that message label while the
                // response excerpt resets; the next live user item replaces it.
                let topic = std::mem::take(&mut self.topic);
                let unopened = self.unopened.take();
                let pending_receipt = self.pending_receipt.take();
                *self = Self {
                    topic,
                    unopened,
                    pending_receipt,
                    ..Default::default()
                };
            }
            Event::Reset { .. } => *self = Self::default(),
            Event::Item(item) if item.role == Role::User => {
                // A provider may have no conversation title. Use only its
                // current live message as a short opt-in label; this is
                // turn context, not a persisted canonical channel name.
                // Never page history or read request answers/defaults.
                // What cagents or another agent sent there is named as the
                // transcript names it, never by its words: the person did
                // not write them. A notice, such as cagents carrying on
                // after an update, goes on with the task the person named
                // when there is one.
                let recognized = super::internal_prompt(item);
                let content = recognized.as_ref().unwrap_or(&item.content);
                if let ItemContent::Text {
                    text,
                    thinking: false,
                    ..
                } = content
                {
                    self.pending_receipt = None;
                    self.unopened = crate::agent_execution::mailbox::may_be_frame(item)
                        .then(|| std::sync::Arc::new(item.clone()));
                    let came = super::run_again::came(text);
                    self.topic = presentation::preview(came.as_deref().unwrap_or(text));
                } else if matches!(content, ItemContent::Delivery { .. }) {
                    if matches!(
                        content,
                        ItemContent::Delivery {
                            kind: DeliveryKind::Notice,
                            ..
                        }
                    ) && self.pending_receipt.is_some()
                    {
                        return;
                    }
                    self.pending_receipt = None;
                    self.unopened = None;
                    self.observe_delivery(content);
                }
            }
            Event::Item(item) if item.role == Role::Assistant => match &item.content {
                ItemContent::Text {
                    text,
                    thinking: false,
                    phase,
                } => {
                    if self.final_response && *phase != Phase::Final {
                        return;
                    }
                    // An item for a message that was arriving is all of it. A
                    // new one may only be how it opens.
                    let whole = self.id == item.id;
                    if !whole {
                        self.settle();
                    }
                    self.id = bounded(&item.id, 1024);
                    self.text = bounded(text, RETAINED_BYTES);
                    self.final_response = *phase == Phase::Final;
                    if whole {
                        self.settle();
                    }
                }
                ItemContent::Command { label, status, .. } => {
                    self.settle();
                    let label = presentation::preview(label);
                    self.fallback = format!(
                        "{}{}",
                        tool_verb(*status, "Command"),
                        if label.is_empty() {
                            String::new()
                        } else {
                            format!(": {label}")
                        }
                    );
                }
                ItemContent::Tool { name, status, .. } => {
                    self.settle();
                    self.fallback = format!(
                        "{}: {}",
                        tool_verb(*status, "Tool"),
                        presentation::title(name)
                    );
                }
                _ => self.settle(),
            },
            Event::TextDelta {
                id,
                role: Role::Assistant,
                thinking: false,
                delta,
            } => {
                if id != &self.id {
                    if self.final_response {
                        return;
                    }
                    self.settle();
                    self.id = bounded(id, 1024);
                    self.text.clear();
                }
                let available = RETAINED_BYTES.saturating_sub(self.text.len());
                self.text.push_str(&bounded(delta, available));
            }
            _ => {}
        }
    }

    /// The message in `text` is whole, or the agent went on from it, so it is
    /// worded: once, unless more of it came since.
    fn settle(&mut self) {
        if self.text.is_empty() || (self.settled.1 == self.text.len() && self.settled.0 == self.id)
        {
            return;
        }
        self.said = self.words();
        self.settled = (self.id.clone(), self.text.len());
    }

    fn observe_delivery(&mut self, content: &ItemContent) {
        if let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            ..
        } = content
            && (*kind != DeliveryKind::Notice || self.topic.is_empty())
        {
            self.topic =
                presentation::preview(&super::delivery_heading(*kind, from, sender, summary));
        }
    }

    /// Holds the label of a prompt that may be another agent's message
    /// until its receipt is verified.
    pub fn defer_receipt(&mut self, item: &super::Item) {
        let unverified = match &item.content {
            ItemContent::Text {
                text,
                thinking: false,
                ..
            } => presentation::preview(text),
            _ => String::new(),
        };
        self.unopened = None;
        self.pending_receipt = Some((item.id.clone(), unverified));
    }

    pub fn pending_receipt(&self) -> Option<&str> {
        self.pending_receipt.as_ref().map(|(id, _)| id.as_str())
    }

    /// Applies the verified delivery, or, when no receipt proved one, the
    /// prompt's own label.
    pub fn settle_receipt(&mut self, content: Option<&ItemContent>) {
        let Some((_, unverified)) = self.pending_receipt.take() else {
            return;
        };
        match content {
            Some(content) => self.observe_delivery(content),
            None if !unverified.is_empty() => self.topic = unverified,
            None => {}
        }
    }

    /// Names the turn by the message that began it, when `recognize` opens
    /// that prompt as a sealed message: a provider adapter observes its
    /// stream before the runtime that holds the seal does.
    pub fn open_frames(&mut self, recognize: impl FnOnce(&mut super::Item)) {
        let Some(unopened) = self.unopened.take() else {
            return;
        };
        let mut item = std::sync::Arc::unwrap_or_clone(unopened);
        recognize(&mut item);
        if !crate::agent_execution::mailbox::may_be_frame(&item) {
            self.observe(&Event::Item(item));
        }
    }

    /// The provider's title or the latest live prompt's safe label.
    pub fn conversation(&self, provider_title: Option<&str>) -> String {
        let title = presentation::title(provider_title.unwrap_or_default());
        if !title.is_empty() {
            title
        } else if self.pending_receipt.is_some() {
            "Message awaiting verification".into()
        } else {
            presentation::title(&self.topic)
        }
    }

    /// What the latest prompt asks, in the words of the person or named by who
    /// else sent it. Empty until one is known.
    pub fn asked(&self) -> &str {
        if self.pending_receipt.is_some() {
            ""
        } else {
            &self.topic
        }
    }

    /// The last whole message of the turn, in a line. Empty until there is
    /// one.
    pub fn said(&self) -> &str {
        &self.said
    }

    /// How the turn's last message opens, whole or not, in a line.
    pub fn words(&self) -> String {
        presentation::plain_preview(&presentation::preview(&self.text))
    }

    /// The last exchange of history read back, each side by its own item.
    pub(super) fn read_back(asked: &super::Item, answered: Option<&super::Item>) -> Self {
        let mut preview = Self::default();
        for item in std::iter::once(asked).chain(answered) {
            preview.observe(&Event::Item(item.clone()));
        }
        // It may be another agent's, which nothing here can check.
        if preview.unopened.take().is_some() {
            preview.topic.clear();
        }
        preview
    }

    /// Bounded response text for a live outcome.
    pub fn response(&self, error: Option<&str>, kind: Kind) -> String {
        if matches!(kind, Kind::Failed | Kind::Interrupted) {
            // In the provider's words, without an adapter's code above them.
            presentation::preview(super::failure::reported_text(error.unwrap_or_default()))
        } else {
            let text = presentation::preview(&self.text);
            presentation::plain_preview(if text.is_empty() {
                &self.fallback
            } else {
                &text
            })
        }
    }
}

#[cfg(feature = "host")]
fn tool_verb(status: ToolStatus, noun: &str) -> String {
    format!(
        "{noun} {}",
        match status {
            ToolStatus::Running => "activity",
            ToolStatus::Succeeded => "completed",
            ToolStatus::Failed => "failed",
            ToolStatus::Denied => "denied",
            ToolStatus::Stopped => "stopped",
            ToolStatus::Ended => "ended",
            // Not "waiting", which reads as the reader being needed.
            ToolStatus::Waiting => "waiting on background work",
        }
    )
}

#[cfg(feature = "host")]
fn bounded(text: &str, bytes: usize) -> String {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;

    #[test]
    fn streaming_preview_is_bounded_before_retention() {
        let mut preview = Preview::default();
        for _ in 0..100 {
            preview.observe(&Event::TextDelta {
                id: "answer".into(),
                role: Role::Assistant,
                thinking: false,
                delta: "🦀".repeat(10000),
            });
        }
        assert!(preview.text.len() <= RETAINED_BYTES);
        assert!(
            preview.response(None, Kind::Succeeded).chars().count() <= presentation::PREVIEW_LIMIT
        );
    }
}
