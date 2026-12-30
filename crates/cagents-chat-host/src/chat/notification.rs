//! Notification context derived from one decoded provider frame.

pub use cagents::chat::notification::Preview;

use super::{Event, Request, RequestKind, Snapshot};
use crate::chat::failure::says_mode_set;
use crate::digest::hex;
use crate::notifications::{Content, Kind, RequestType, presentation};
use std::collections::HashSet;

const RETAINED_BYTES: usize = 8192;

fn bounded(text: &str, bytes: usize) -> String {
    text[..text.floor_char_boundary(text.len().min(bytes))].to_owned()
}

pub(super) fn observe(preview: &mut Preview, event: &Event, pending: &HashSet<String>) {
    if let Event::Item(item) = event
        && pending.contains(&item.id)
        && crate::agent_execution::mailbox::may_need_receipt(item)
    {
        preview.defer_receipt(item);
    } else {
        preview.observe(event);
    }
}

/// The error of `state`, unless it only tells of a permission mode, which no
/// turn failed by.
fn failure(state: &Snapshot) -> Option<&str> {
    state
        .error
        .as_deref()
        .filter(|message| !says_mode_set(message))
}

/// Notification preview for one settled turn, together with whether the
/// raw provider error (before stripping adapter codes or truncating to a
/// preview) was a usage limit.
pub(crate) struct FrameOutcome {
    pub content: Content,
    pub out_of_usage: bool,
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
            error: bounded(failure(state).unwrap_or_default(), RETAINED_BYTES),
            preview: state.notification_preview.as_ref().clone(),
        }
    }
    fn content(&self, kind: Kind) -> Content {
        Content {
            conversation: self.preview.conversation(Some(&self.conversation)),
            preview: self.preview.response(Some(&self.error), kind),
            request: None,
        }
    }
    fn outcome(&self, provider: Option<crate::agent::Provider>, kind: Kind) -> FrameOutcome {
        let out_of_usage = kind == Kind::Failed
            && provider.is_some_and(|provider| {
                crate::chat::failure::Failure::parse(provider, &self.error).is_some_and(|failure| {
                    failure.kind == crate::chat::failure::FailureKind::AccountLimit
                })
            });
        FrameOutcome {
            content: self.content(kind),
            out_of_usage,
        }
    }
    #[cfg(test)]
    pub fn project(
        self,
        events: &[Event],
        pending_receipts: &HashSet<String>,
    ) -> std::collections::VecDeque<Content> {
        self.project_outcomes(None, events, pending_receipts)
            .into_iter()
            .map(|outcome| outcome.content)
            .collect()
    }
    /// Keep the authoritative event order; enrich only the first 64 outcomes of
    /// a pathological frame, with remaining evidence still metadata-only.
    pub fn project_outcomes(
        mut self,
        provider: Option<crate::agent::Provider>,
        events: &[Event],
        pending_receipts: &HashSet<String>,
    ) -> std::collections::VecDeque<FrameOutcome> {
        const CONTEXTS: usize = 64;
        fn flush(
            basis: &FrameContext,
            provider: Option<crate::agent::Provider>,
            pending: &mut Vec<Kind>,
            out: &mut std::collections::VecDeque<FrameOutcome>,
        ) {
            out.extend(pending.drain(..).map(|kind| basis.outcome(provider, kind)));
        }
        let mut pending = Vec::new();
        let mut out = std::collections::VecDeque::new();
        let mut contexts = 0;
        for event in events {
            if matches!(event, Event::TurnStarted | Event::Reset { .. }) {
                flush(&self, provider, &mut pending, &mut out);
                self.preview.observe(event);
                self.error.clear();
                if matches!(event, Event::Reset { .. }) {
                    self.session_id = None;
                    self.conversation.clear();
                }
            } else {
                observe(&mut self.preview, event, pending_receipts);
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
                Event::Error { message, .. } if !says_mode_set(message) => {
                    self.error = bounded(message, RETAINED_BYTES);
                }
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
        flush(&self, provider, &mut pending, &mut out);
        out
    }
}

/// Summarize the public field labels and descriptions in a bounded Markdown
/// scan. Field defaults and answers stay out of the preview.
fn public_question_preview(request: &Request) -> Option<String> {
    if request.kind != RequestKind::Question {
        return None;
    }
    // Some providers put the question in the request message and repeat its
    // heading as the field label (OMP); those fields contain input help, not
    // a replacement for that message. Keep the existing meaningful message
    // first in that shape. Claude and Codex put their questions in the
    // fields and use the request message to say that they're waiting.
    let message_first = !crate::chat::QUESTION_WAITING.contains(&request.description.as_str())
        && request
            .fields
            .iter()
            .filter(|field| !field.secret)
            .all(|field| field.label.is_empty() || field.label == request.title);
    let mut text = if message_first {
        bounded(&request.description, RETAINED_BYTES)
    } else {
        String::new()
    };
    for field in request.fields.iter().filter(|field| !field.secret) {
        for part in [field.label.as_str(), field.description.as_str()] {
            if part.is_empty() || text.len() == RETAINED_BYTES {
                continue;
            }
            if !text.is_empty() {
                let separator = bounded(" · ", RETAINED_BYTES - text.len());
                text.push_str(&separator);
            }
            text.push_str(&bounded(part, RETAINED_BYTES - text.len()));
        }
        if text.len() == RETAINED_BYTES {
            break;
        }
    }
    let preview = presentation::preview(&text);
    (!preview.is_empty()).then_some(preview)
}

/// Stream the actionable request metadata into a fixed-size fingerprint.
/// Do not truncate identity, clone its payload, or include secret answers
/// and unrelated streaming/output changes while waiting.
///
/// It covers the leading request, the one the notice describes
/// ([`crate::chat::leading_request`]): the notice is new exactly when what
/// it says is. `asked_as` gives the provider's own id for the one a request is
/// shown under, which changes with anything in the request, also with what a
/// notice doesn't say.
pub(crate) fn waiting_fingerprint<'a>(
    requests: &'a [Request],
    asked_as: impl Fn(&str) -> Option<&'a str>,
) -> Option<String> {
    use sha2::{Digest, Sha256};
    let request = crate::chat::leading_request(requests)?;
    let mut digest = Sha256::new();
    for text in [
        asked_as(&request.id).unwrap_or(&request.id),
        request.title.as_str(),
        request.description.as_str(),
    ] {
        digest.update(text.len().to_le_bytes());
        digest.update(text.as_bytes());
    }
    digest.update([match request.kind {
        RequestKind::Approval => 0,
        RequestKind::Question => 1,
        RequestKind::Consent => 2,
        RequestKind::Plan => 3,
    }]);
    // A provider can replace a question or its options under the same RPC ID.
    // This fingerprint is internal, never a preview or serialized evidence;
    // secret prompt changes still need fresh attention. Answer/default
    // values never define a new notice or enter this digest.
    for field in &request.fields {
        digest.update([0]);
        for text in [
            field.id.as_str(),
            field.label.as_str(),
            field.description.as_str(),
        ] {
            digest.update(text.len().to_le_bytes());
            digest.update(text.as_bytes());
        }
        digest.update([u8::from(field.multiple), u8::from(field.secret)]);
        digest.update(field.choices.len().to_le_bytes());
        for choice in &field.choices {
            for text in [
                choice.id.as_str(),
                choice.label.as_str(),
                choice.description.as_str(),
            ] {
                digest.update(text.len().to_le_bytes());
                digest.update(text.as_bytes());
            }
        }
    }
    Some(hex(&digest.finalize()))
}

/// What a notice calls a request of this `kind`.
fn request_type(kind: RequestKind) -> RequestType {
    match kind {
        RequestKind::Approval => RequestType::Approval,
        RequestKind::Plan => RequestType::Plan,
        RequestKind::Question => RequestType::Question,
        RequestKind::Consent => RequestType::Consent,
    }
}

/// What a notice says of the request among `requests` that it describes.
fn waiting_preview(requests: &[Request]) -> Option<(RequestType, String)> {
    let request = crate::chat::leading_request(requests)?;
    // Public question prompts are useful; field initial/answer
    // values and all secret fields stay out of the excerpt.
    let mut preview = public_question_preview(request)
        .unwrap_or_else(|| presentation::preview(&request.description));
    if preview.is_empty() {
        preview = presentation::preview(&request.title);
    }
    Some((request_type(request.kind), preview))
}

/// The content of a notice that `requests` wait in the conversation `title`.
pub(crate) fn waiting_content(title: Option<&str>, requests: &[Request]) -> Option<Content> {
    let (request, preview) = waiting_preview(requests)?;
    Some(Content {
        conversation: presentation::title(title.unwrap_or_default()),
        preview: presentation::plain_preview(&preview),
        request: Some(request),
    })
}

/// Compose notification content from resident metadata, without paging the transcript.
pub(crate) fn notification_content(state: &Snapshot, kind: Kind) -> Content {
    let mut content = Content {
        conversation: state
            .notification_preview
            .conversation(state.title.as_deref()),
        preview: String::new(),
        request: None,
    };
    if kind == Kind::Waiting
        && let Some((request, preview)) = waiting_preview(&state.requests)
    {
        content.request = Some(request);
        content.preview = preview;
    }
    if content.preview.is_empty() {
        content.preview = state.notification_preview.response(failure(state), kind);
    }
    content.preview = presentation::plain_preview(&content.preview);
    content
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{
        CONTINUE_AFTER_UPDATE, CONTINUED_AFTER_UPDATE_NOTICE, DeliveryKind, Item, ItemContent,
        Phase, Role,
    };
    use std::sync::Arc;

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
            let contexts =
                FrameContext::capture(&Snapshot::default()).project(&events, &HashSet::new());
            assert_eq!(contexts.len(), 1);
            assert_eq!(contexts[0].preview, "Exact final response");
        }
    }

    #[test]
    fn a_failure_is_told_without_the_code_its_adapter_puts_above_it() {
        use crate::chat::failure::{CodexErrorCode, codex_error_report};
        let words = "Your workspace is out of credits.";
        let report = codex_error_report(CodexErrorCode::UsageLimit, words.into());
        assert_ne!(report, words);
        let contexts = FrameContext::capture(&Snapshot::default()).project_outcomes(
            Some(crate::agent::Provider::Codex),
            &[
                Event::Error {
                    message: report,
                    fatal: false,
                },
                Event::TurnFinished {
                    key: Some("turn".into()),
                    outcome: Kind::Failed,
                },
            ],
            &HashSet::new(),
        );
        assert_eq!(contexts[0].content.preview, words);
        assert!(contexts[0].out_of_usage);

        // Claude's adapter-coded rate limit is kept out of the preview too,
        // yet still marks the outcome as out of usage before truncation.
        let claude = crate::chat::failure::claude_error_report("rate_limit", "Slow down");
        let contexts = FrameContext::capture(&Snapshot::default()).project_outcomes(
            Some(crate::agent::Provider::Claude),
            &[
                Event::Error {
                    message: claude,
                    fatal: false,
                },
                Event::TurnFinished {
                    key: Some("turn".into()),
                    outcome: Kind::Failed,
                },
            ],
            &HashSet::new(),
        );
        assert_eq!(contexts[0].content.preview, "Slow down");
        assert!(contexts[0].out_of_usage);
    }

    #[test]
    fn a_failure_is_not_told_as_the_permission_mode_that_was_set() {
        let error = |message: String| Event::Error {
            message,
            fatal: false,
        };
        let set = format!("{} part of it isn't.", crate::chat::failure::MODE_SET);
        let state = Snapshot {
            error: Some(set.clone()),
            ..Snapshot::default()
        };
        let contexts = FrameContext::capture(&state).project(
            &[
                error("Actual provider failure".into()),
                error(set.clone()),
                Event::TurnFinished {
                    key: Some("turn".into()),
                    outcome: Kind::Failed,
                },
            ],
            &HashSet::new(),
        );
        assert_eq!(contexts[0].preview, "Actual provider failure");
        assert!(
            !notification_content(&state, Kind::Failed)
                .preview
                .contains(&set)
        );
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
        let contexts = FrameContext::capture(&state).project(&events, &HashSet::new());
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
            FrameContext::capture(&state)
                .project(&events, &HashSet::new())
                .len(),
            64,
            "extra evidence remains metadata-only with bounded context storage"
        );
    }

    /// A plan's notice says a plan waits for review, and shows where it starts.
    #[test]
    fn a_plan_notice_names_the_plan() {
        use crate::chat::{Request, RequestKind};
        let snapshot = Snapshot {
            requests: vec![Request {
                kind: RequestKind::Plan,
                id: "plan".into(),
                title: "Claude proposed a plan".into(),
                description: "# Retry failed uploads\n\nThe worker gives up.".into(),
                fields: vec![],
                actions: vec![],
                subject: None,
            }],
            ..Default::default()
        };
        let content = notification_content(&snapshot, Kind::Waiting);
        assert_eq!(content.request, Some(RequestType::Plan));
        assert!(
            content.preview.starts_with("Retry failed uploads"),
            "{}",
            content.preview
        );
    }

    #[test]
    fn notification_question_context_uses_public_metadata_without_answer_values() {
        use crate::chat::{Choice, Field, Request, RequestKind};
        let mut snapshot = Snapshot {
            requests: vec![Request {
                kind: RequestKind::Question,
                id: "question".into(),
                title: "Provider questions".into(),
                description: "Provider is waiting for your answers.".into(),
                fields: vec![
                    Field {
                        id: "public".into(),
                        label: "Migration".into(),
                        description: "Which `config_file.rs` strategy?".into(),
                        choices: vec![Choice {
                            id: "keep".into(),
                            label: "Keep".into(),
                            description: "Keep existing".into(),
                        }],
                        multiple: false,
                        secret: false,
                        initial: "PRIVATE_ANSWER".into(),
                        choices_only: false,
                    },
                    Field {
                        id: "secret".into(),
                        label: "PRIVATE_LABEL".into(),
                        description: "PRIVATE_DESCRIPTION".into(),
                        choices: vec![],
                        multiple: false,
                        secret: true,
                        initial: "PRIVATE_SECRET".into(),
                        choices_only: false,
                    },
                ],
                actions: vec![],
                subject: None,
            }],
            ..Default::default()
        };
        let content = notification_content(&snapshot, Kind::Waiting);
        assert!(content.preview.contains("Which config_file.rs strategy?"));
        assert!(!content.preview.contains("PRIVATE"));
        let original = waiting_fingerprint(&snapshot.requests, |_| None);
        snapshot.requests[0].fields[0].initial = "EDITED_ANSWER".into();
        snapshot.requests[0].fields[1].initial = "EDITED_SECRET".into();
        assert_eq!(waiting_fingerprint(&snapshot.requests, |_| None), original);
        snapshot.requests[0].fields[1].label = "EDITED_SECRET_LABEL".into();
        let changed_secret_prompt = waiting_fingerprint(&snapshot.requests, |_| None);
        assert_ne!(changed_secret_prompt, original);
        assert!(
            !notification_content(&snapshot, Kind::Waiting)
                .preview
                .contains("SECRET_LABEL")
        );
        snapshot.requests[0].fields[0].choices[0].label = "Keep revised option".into();
        assert_ne!(
            waiting_fingerprint(&snapshot.requests, |_| None),
            changed_secret_prompt
        );
        snapshot.requests[0].fields[0].label = "λ".repeat(RETAINED_BYTES * 2);
        let content = notification_content(&snapshot, Kind::Waiting);
        assert!(content.preview.chars().count() <= 240);
        assert!(!content.preview.chars().any(char::is_control));
    }

    /// A notice is new when the request it describes is, and only then.
    #[test]
    fn the_waiting_fingerprint_follows_the_request_the_notice_describes() {
        use crate::chat::{Request, RequestKind};
        let request = |kind, id: &str| Request {
            kind,
            id: id.into(),
            title: id.into(),
            description: String::new(),
            fields: vec![],
            actions: vec![],
            subject: None,
        };
        let approval = vec![request(RequestKind::Approval, "deploy")];
        let mut both = vec![
            request(RequestKind::Question, "platforms"),
            request(RequestKind::Approval, "deploy"),
        ];
        // A question arriving ahead of the approval changes nothing the notice says.
        assert_eq!(
            waiting_fingerprint(&both, |_| None),
            waiting_fingerprint(&approval, |_| None)
        );
        // Another approval in its place is news, though the question still leads the list.
        let before = waiting_fingerprint(&both, |_| None);
        both[1] = request(RequestKind::Approval, "publish");
        assert_ne!(waiting_fingerprint(&both, |_| None), before);
        let content = notification_content(
            &Snapshot {
                requests: both,
                ..Default::default()
            },
            Kind::Waiting,
        );
        assert_eq!(content.request, Some(RequestType::Approval));
    }

    #[test]
    fn notification_topic_fallback_is_bounded_and_fenced_to_live_messages() {
        let mut state = Snapshot::default();
        let message = |text: &str| {
            Event::Item(Item {
                id: "current-user".into(),
                role: Role::User,
                at: None,
                started_at: None,
                content: ItemContent::Text {
                    text: text.into(),
                    thinking: false,
                    phase: Phase::Final,
                },
            })
        };
        Arc::make_mut(&mut state.notification_preview).observe(&message("Repair `config_file.rs`"));
        assert_eq!(
            notification_content(&state, Kind::Waiting).conversation,
            "Repair config_file.rs"
        );
        state.title = Some("Provider conversation name".into());
        assert_eq!(
            notification_content(&state, Kind::Succeeded).conversation,
            "Provider conversation name"
        );
        state.title = None;
        Arc::make_mut(&mut state.notification_preview).observe(&Event::TurnStarted);
        assert_eq!(
            notification_content(&state, Kind::Waiting).conversation,
            "Repair config_file.rs"
        );
        Arc::make_mut(&mut state.notification_preview).observe(&message("Review the next change"));
        assert_eq!(
            notification_content(&state, Kind::Waiting).conversation,
            "Review the next change"
        );
        Arc::make_mut(&mut state.notification_preview).observe(&message(&"🦀".repeat(100_000)));
        assert!(
            notification_content(&state, Kind::Succeeded)
                .conversation
                .chars()
                .count()
                <= presentation::TITLE_LIMIT
        );
        Arc::make_mut(&mut state.notification_preview).observe(&Event::Reset {
            reason: "Fixture new conversation".into(),
        });
        assert!(
            notification_content(&state, Kind::Succeeded)
                .conversation
                .is_empty()
        );
    }

    /// A turn that cagents or another agent began is never named by the
    /// words it sent: the person did not write them. Cagents carrying on
    /// after an update goes on with the person's task, or says it carried
    /// on when nothing named one; a message is named by who sent it.
    #[test]
    fn notification_topic_never_quotes_a_prompt_the_person_did_not_send() {
        let user = |content: ItemContent| {
            Event::Item(Item {
                id: "current-user".into(),
                role: Role::User,
                at: None,
                started_at: None,
                content,
            })
        };
        let text = |text: &str| ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: Phase::Final,
        };
        let topic = |preview: &Preview| preview.conversation(None);
        let carry_on = user(text(CONTINUE_AFTER_UPDATE));

        let mut preview = Preview::default();
        preview.observe(&carry_on);
        assert_eq!(topic(&preview), CONTINUED_AFTER_UPDATE_NOTICE);

        let mut preview = Preview::default();
        preview.observe(&user(text("Tidy the settings loader")));
        preview.observe(&Event::TurnStarted);
        preview.observe(&carry_on);
        assert_eq!(topic(&preview), "Tidy the settings loader");

        let Event::Item(pending) = user(text("Unverified courier frame")) else {
            unreachable!()
        };
        preview.defer_receipt(&pending);
        preview.observe(&carry_on);
        assert_eq!(preview.pending_receipt(), Some("current-user"));
        assert_eq!(topic(&preview), "Message awaiting verification");
        // Without a receipt, the prompt is the person's own and names the turn.
        let mut unverified = preview.clone();
        unverified.settle_receipt(None);
        assert_eq!(unverified.pending_receipt(), None);
        assert_eq!(topic(&unverified), "Unverified courier frame");

        preview.observe(&user(ItemContent::Delivery {
            kind: DeliveryKind::Message,
            from: "tester".into(),
            sender: "4f2a9c1e".into(),
            summary: "Suite passes".into(),
            body: "All 40 tests pass on the branch.".into(),
        }));
        assert_eq!(topic(&preview), "Message from tester: Suite passes");
        // One a permission bot is given names the chat and what it asks for.
        preview.observe(&user(ItemContent::Delivery {
            kind: DeliveryKind::Message,
            from: "Fix the tests".into(),
            sender: "4f2a9c1e".into(),
            summary: "Asks permission for: cargo test".into(),
            body: "- Folder: /work".into(),
        }));
        assert_eq!(topic(&preview), "Fix the tests: cargo test");

        // A provider's own preview holds a prompt shaped as a sealed frame
        // until the runtime, which holds the seal, opens it.
        let framed = "[cagents message · seal 00] All 40 tests pass";
        let mut preview = Preview::default();
        preview.observe(&user(text(framed)));
        // Claude records the prompt before its turn starts.
        preview.observe(&Event::TurnStarted);
        let mut forged = preview.clone();
        forged.open_frames(|_| {});
        assert_eq!(
            topic(&forged),
            topic(&preview),
            "not a frame the seal opens"
        );
        preview.open_frames(|item| {
            item.content = ItemContent::Delivery {
                kind: DeliveryKind::Message,
                from: "tester".into(),
                sender: "4f2a9c1e".into(),
                summary: String::new(),
                body: "All 40 tests pass".into(),
            }
        });
        assert_eq!(topic(&preview), "Message from tester");
        preview.open_frames(|_| unreachable!("opened once"));
    }

    #[test]
    fn live_preview_survives_history_paging_and_turn_reset_clears_it() {
        let mut state = Snapshot::default();
        Arc::make_mut(&mut state.notification_preview).observe(&Event::TurnStarted);
        Arc::make_mut(&mut state.notification_preview).observe(&Event::Item(Item {
            id: "answer".into(),
            role: Role::Assistant,
            at: None,
            started_at: None,
            content: ItemContent::Text {
                text: "**Done.**\n```sh\nsecret tool output\n```\nAll tests passed.".into(),
                thinking: false,
                phase: Phase::Final,
            },
        }));
        state.items = vec![Arc::new(Item {
            id: "old".into(),
            role: Role::Assistant,
            at: None,
            started_at: None,
            content: ItemContent::Text {
                text: "Old response must not notify".into(),
                thinking: false,
                phase: Phase::Final,
            },
        })];
        assert_eq!(
            notification_content(&state, Kind::Succeeded).preview,
            "Done. All tests passed."
        );
        Arc::make_mut(&mut state.notification_preview).observe(&Event::TurnStarted);
        assert!(
            notification_content(&state, Kind::Succeeded)
                .preview
                .is_empty()
        );
    }

    #[test]
    fn producer_to_desktop_preserves_plain_identifiers_and_code_punctuation() {
        for (raw, expected) in [
            (
                "Updated `notification_preview`.",
                "Updated notification_preview.",
            ),
            (
                "Updated config_file.rs and calculated 2 * 3.",
                "Updated config_file.rs and calculated 2 * 3.",
            ),
            ("```rust\nlet x = *ptr;\n```", "let x = *ptr;"),
        ] {
            let mut state = Snapshot::default();
            Arc::make_mut(&mut state.notification_preview).observe(&Event::Item(Item {
                id: "answer".into(),
                role: Role::Assistant,
                at: None,
                started_at: None,
                content: ItemContent::Text {
                    text: raw.into(),
                    thinking: false,
                    phase: Phase::Final,
                },
            }));
            let mut event = crate::notifications::Event::session(
                crate::model::TerminalId::new(),
                crate::agent::Provider::Codex,
                "/repo".into(),
                crate::notifications::Evidence {
                    key: "turn".into(),
                    kind: Kind::Succeeded,
                },
            );
            event.content = Some(notification_content(&state, Kind::Succeeded));
            assert!(presentation::message(&event, true).body.ends_with(expected));
        }
    }
}
