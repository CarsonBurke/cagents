//! Plain, bounded notification text. Desktop servers own the toast's layout;
//! provider Markdown and terminal control sequences are never toast markup.

const INPUT_LIMIT: usize = 8192;
pub const PREVIEW_LIMIT: usize = 240;
pub const TITLE_LIMIT: usize = 80;

#[derive(Debug, PartialEq, Eq)]
pub struct Message {
    pub title: String,
    pub body: String,
    pub action: &'static str,
    pub needs_input: bool,
}

pub fn message(event: &super::Event, previews: bool) -> Message {
    message_from(event, previews, None)
}

/// The notice of another computer's daemon, saved here as `device`. Its name
/// leads the title, the one line every desktop shows.
pub fn device_message(event: &super::Event, previews: bool, device: &str) -> Message {
    let mut message = message_from(event, previews, Some(device));
    message.title = format!("{device} · {}", message.title);
    message
}

fn message_from(event: &super::Event, previews: bool, device: Option<&str>) -> Message {
    use super::{Kind, RequestType, Target};
    let content = event.content.clone();
    let content = if previews {
        content
    } else {
        content.and_then(super::Content::unquoted)
    };
    let content = content.as_ref();
    let excerpt = content
        .map(|content| plain_preview(&content.preview))
        .filter(|value| !value.is_empty());
    let not_resumed;
    let outcome = match event.evidence.kind {
        Kind::Succeeded => "Response ready",
        Kind::Failed if matches!(event.target, Target::Automation { .. }) => {
            if event.evidence.key.ends_with(super::FAILED_RUN) {
                "Scheduled run failed"
            } else {
                "Scheduled run skipped"
            }
        }
        Kind::Failed if event.evidence.out_of_usage() => event.evidence.label(),
        Kind::Failed => "Run failed",
        // A turn the person stopped, in the words the transcript uses.
        Kind::Cancelled => "Run stopped",
        // Its work may have finished, partly or not at all, in the words
        // the transcript uses.
        Kind::Interrupted => "Outcome unknown",
        Kind::Waiting if matches!(event.target, Target::Automation { .. }) => {
            // An automation's key says what it waits for, after its identity.
            if event.evidence.key.split(':').nth(2) == Some("start") {
                "Could not start"
            } else {
                "Sign-in needed"
            }
        }
        Kind::Waiting => match content.and_then(|content| content.request) {
            Some(RequestType::Approval) => "Approval needed",
            Some(RequestType::Question) => "Question for you",
            Some(RequestType::Consent) => "Consent requested",
            Some(RequestType::Plan) => "Plan to review",
            None => "Needs your input",
        },
        Kind::ReviewRequested => "Review requested",
        Kind::MessageReceived => "Messages waiting",
        Kind::AutomationPaused | Kind::AutomationBlocked => "Automation paused",
        Kind::NotResumed => {
            not_resumed = format!(
                "Did not resume when {} started",
                device.unwrap_or("this computer")
            );
            not_resumed.as_str()
        }
        Kind::MergedWorktree => {
            if excerpt.is_some() {
                "Merged worktree"
            } else if let Target::MergedWorktree(worktree) = &event.target {
                worktree.reason.desktop_summary()
            } else {
                "Merged worktree needs review before deletion"
            }
        }
    };
    let inbox = matches!(event.target, Target::SessionInbox(_));
    let context = if inbox {
        String::new()
    } else {
        title(&super::context(event))
    };
    let conversation = content
        .map(|content| title(&content.conversation))
        .filter(|value| !value.is_empty());
    let title = conversation.unwrap_or_else(|| {
        if context.is_empty() {
            outcome.into()
        } else {
            context.clone()
        }
    });
    // Some desktop servers show only the first body line. Put the useful
    // context beside its event distinction, ahead of secondary attribution.
    let mut body = match &excerpt {
        Some(excerpt) => format!("{outcome}: {excerpt}"),
        None => outcome.to_owned(),
    };
    if inbox {
        body.push('\n');
        body.push_str(&super::context(event));
    }
    if !context.is_empty() && context != title {
        body.push_str(if excerpt.is_some() { "\n" } else { " · " });
        body.push_str(&context);
    }
    Message {
        title,
        body,
        action: match event.target {
            Target::PullRequest(_) => "Open review",
            Target::SessionInbox(_) => "Open terminal",
            Target::Automation { .. } => "Open automation",
            Target::MergedWorktree(_) => "Open worktree",
            // It opens under Automations, which leads on to its conversation.
            Target::AgentRun(_) => "Open run",
            _ => "Open conversation",
        },
        needs_input: event.evidence.kind.asks(),
    }
}

/// A bounded excerpt for a system surface. Prefer prose over fenced code;
/// retain a short code excerpt when the response consists entirely of code.
/// Never inspect more than 8 KiB, even for an adversarial long provider item.
pub fn preview(text: &str) -> String {
    excerpt(text, true)
}

/// [`preview`] for a list of results, where a table's cells say little without
/// their columns: they are read only when the response has nothing else.
pub fn result_line(text: &str) -> String {
    excerpt(text, false)
}

fn excerpt(text: &str, tables: bool) -> String {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
    let clean = without_controls(text);
    let mut prose = String::new();
    let mut aside = String::new();
    let mut in_aside = false;
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(&clean, options) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_aside = true,
            Event::Start(Tag::Table(_)) if !tables => in_aside = true,
            Event::End(TagEnd::CodeBlock | TagEnd::Table) => {
                in_aside = false;
                aside.push(' ');
            }
            Event::Text(text) | Event::Code(text) => {
                if in_aside {
                    aside.push_str(&text);
                } else {
                    prose.push_str(&text);
                }
            }
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::BlockQuote(_)
                | TagEnd::Item
                | TagEnd::TableCell
                | TagEnd::TableRow
                | TagEnd::TableHead,
            ) => {
                if in_aside {
                    aside.push(' ');
                } else {
                    prose.push(' ');
                }
            }
            // HTML tags, link destinations, language markers and formatting
            // delimiters are presentation, not the user's readable excerpt.
            _ => {}
        }
    }
    bounded_words(
        if prose.trim().is_empty() {
            &aside
        } else {
            &prose
        },
        PREVIEW_LIMIT,
    )
}

pub fn title(text: &str) -> String {
    bounded_words(&without_controls(text), TITLE_LIMIT)
}

/// Content is already plain text from the producer. Bound/control-filter it
/// without interpreting literal code punctuation as a second Markdown layer.
pub fn plain_preview(text: &str) -> String {
    line(text, PREVIEW_LIMIT)
}

/// [`plain_preview`] of `text` followed by `ending`, with `text` cut rather
/// than `ending` when both do not fit, as for a reason before the command
/// that answers it.
pub fn plain_preview_ending_with(text: &str, ending: &str) -> String {
    line_ending_with(text, ending, PREVIEW_LIMIT)
}

/// Plain `text` as one line of at most `limit` characters: control and
/// terminal sequences removed, whitespace runs and line breaks collapsed to a
/// space, and an ellipsis where it was cut.
pub fn line(text: &str, limit: usize) -> String {
    bounded_words(&without_controls(text), limit)
}

/// [`line`] of `text` followed by `ending`, with `text` cut rather than
/// `ending` when both do not fit in `limit` characters.
pub fn line_ending_with(text: &str, ending: &str, limit: usize) -> String {
    let ending = line(ending, limit);
    if ending.is_empty() {
        return line(text, limit);
    }
    let text = line(text, limit.saturating_sub(ending.chars().count() + 1));
    if text.is_empty() {
        ending
    } else {
        format!("{text} {ending}")
    }
}

/// Whether `character` shows as nothing: a control character other than a line
/// break or tab, or an invisible one. Text holding one reads as less than it
/// is. [`line`] keeps some of these, such as the variation selectors that
/// colour an emoji, and tag characters, which can spell out words. Where
/// nothing may go unseen, take these out first.
pub fn hides(character: char) -> bool {
    (character.is_control() && !matches!(character, '\n' | '\t')) || invisible(character)
}

fn invisible(character: char) -> bool {
    matches!(character, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{e0000}'..='\u{e0fff}')
}

fn without_controls(text: &str) -> String {
    // Work on a UTF-8 boundary and bound scanning before sanitization.
    let mut end = text.len().min(INPUT_LIMIT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut result = String::new();
    let mut chars = text[..end].chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    for control in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&control) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(control) = chars.next() {
                        if control == '\u{7}' {
                            break;
                        }
                        if control == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if matches!(character, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        {
            continue;
        }
        if matches!(character, '\n' | '\r' | '\t') {
            result.push(if character == '\n' { '\n' } else { ' ' });
        } else if !character.is_control() {
            // The portal body is plain text. Preserve literal operator and
            // identifier punctuation; Markdown parsing happens only at source.
            result.push(character);
        }
    }
    result
}

/// Whether `character` draws nothing but a gap: whitespace, or Braille's
/// empty pattern.
pub fn is_blank(character: char) -> bool {
    character.is_whitespace() || character == '\u{2800}'
}

fn bounded_words(text: &str, limit: usize) -> String {
    let mut result = String::new();
    let mut count = 0;
    let mut pending_space = false;
    for character in text.chars() {
        if is_blank(character) {
            pending_space = !result.is_empty();
            continue;
        }
        let needed = 1 + usize::from(pending_space);
        if count + needed > limit {
            while result.ends_with(' ') {
                result.pop();
            }
            if count == limit {
                result.pop();
            }
            result.push('…');
            return result;
        }
        if pending_space {
            result.push(' ');
            count += 1;
        }
        result.push(character);
        count += 1;
        pending_space = false;
    }
    result
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn an_automations_run_is_named_and_its_action_says_where_it_goes() {
        let event = crate::notifications::Event {
            target: crate::notifications::Target::AgentRun(crate::model::RunId::new()),
            source_session: None,
            provider: Some(crate::agent::Provider::Claude),
            directory: Some("/project/atlas".into()),
            destination: None,
            evidence: crate::notifications::Evidence {
                key: "run".into(),
                kind: crate::notifications::Kind::Failed,
            },
            content: Some(crate::notifications::Content {
                conversation: "Nightly review".into(),
                ..Default::default()
            }),
        };
        let rich = message(&event, true);
        assert_eq!(rich.title, "Nightly review");
        assert_eq!(rich.body, "Run failed · Claude Code · atlas");
        assert_eq!(rich.action, "Open run");
        let private = message(&event, false);
        assert_eq!(private.title, "Claude Code · atlas");
        assert_eq!(private.body, "Run failed");
        assert_eq!(private.action, "Open run");
    }

    #[test]
    fn semantic_content_is_opt_in_and_request_actions_never_approve() {
        let mut event = crate::notifications::Event::session(
            crate::model::TerminalId::new(),
            crate::agent::Provider::Codex,
            "/project/worktree".into(),
            crate::notifications::Evidence {
                key: "request-one".into(),
                kind: crate::notifications::Kind::Waiting,
            },
        );
        event.content = Some(crate::notifications::Content {
            conversation: "Refactor authentication".into(),
            preview: "May I edit the login handler?".into(),
            request: Some(crate::notifications::RequestType::Approval),
        });
        let private = message(&event, false);
        assert!(!private.title.contains("authentication"));
        assert_eq!(private.body, "Approval needed");
        let rich = message(&event, true);
        assert_eq!(rich.title, "Refactor authentication");
        assert_eq!(
            rich.body,
            "Approval needed: May I edit the login handler?\nCodex · worktree"
        );
        assert_eq!(rich.action, "Open conversation");
        assert!(rich.needs_input);
    }

    #[test]
    fn collapsed_desktop_captions_keep_the_outcome_and_useful_excerpt_together() {
        use crate::notifications::{Content, Event, Evidence, Kind, RequestType};
        for (kind, request, excerpt, expected) in [
            (
                Kind::Succeeded,
                None,
                "Migration ready. Preserved config_file.rs and verified the rollback plan.",
                "Response ready: Migration ready. Preserved config_file.rs and verified the rollback plan.",
            ),
            (
                Kind::Waiting,
                Some(RequestType::Question),
                "Updated B: preserve config_file.rs?",
                "Question for you: Updated B: preserve config_file.rs?",
            ),
            (
                Kind::Waiting,
                Some(RequestType::Plan),
                "Retry failed uploads",
                "Plan to review: Retry failed uploads",
            ),
            (
                Kind::Cancelled,
                None,
                "Running the integration suite.",
                "Run stopped: Running the integration suite.",
            ),
            (
                Kind::Failed,
                None,
                "Migration validation failed: config_file.rs contains an incompatible schema.",
                "Run failed: Migration validation failed: config_file.rs contains an incompatible schema.",
            ),
        ] {
            let mut event = Event::session(
                crate::model::TerminalId::new(),
                crate::agent::Provider::Codex,
                "/project/worktree".into(),
                Evidence {
                    key: "caption".into(),
                    kind,
                },
            );
            event.content = Some(Content {
                conversation: "Migration review A".into(),
                preview: excerpt.into(),
                request,
            });
            let rich = message(&event, true);
            assert_eq!(rich.title, "Migration review A");
            assert_eq!(rich.body.lines().next(), Some(expected));
            assert_eq!(rich.body.lines().nth(1), Some("Codex · worktree"));
            // With previews off it still says what kind of answer is wanted.
            let private = message(&event, false);
            assert!(!private.body.contains(excerpt));
            assert!(!private.title.contains("Migration"));
            assert_eq!(
                private.body.lines().next(),
                expected.strip_suffix(&format!(": {excerpt}"))
            );
        }
    }

    #[test]
    fn empty_or_disabled_previews_keep_the_original_body_layout() {
        use crate::notifications::{Content, Event, Evidence, Kind};
        let mut event = Event::session(
            crate::model::TerminalId::new(),
            crate::agent::Provider::Codex,
            "/project/worktree".into(),
            Evidence {
                key: "empty-caption".into(),
                kind: Kind::Succeeded,
            },
        );
        let original = message(&event, false);
        assert_eq!(original.title, "Codex · worktree");
        assert_eq!(original.body, "Response ready");
        event.content = Some(Content {
            conversation: "Migration review A".into(),
            preview: String::new(),
            request: None,
        });
        assert_eq!(message(&event, false), original);
        assert_eq!(
            message(&event, true).body,
            "Response ready · Codex · worktree"
        );
    }

    #[test]
    fn prose_wins_over_code_and_control_garbage() {
        let input = "\u{1b}[32m## Finished\u{1b}[0m\n\nUpdated **authentication**.\n```rust\nfn secret() {}\n```\n[Tests passed](https://private.example/token).\u{202e}";
        assert_eq!(
            preview(input),
            "Finished Updated authentication. Tests passed."
        );
    }

    #[test]
    fn prose_wins_over_a_table_in_a_list_of_results() {
        let table = "| Issue | What I did |\n| --- | --- |\n| [#311](https://private.example) Tiles flicker | Labelled `bug` |\n";
        assert_eq!(
            result_line(&format!("## New issues: 1\n\n{table}\n**#311 needs you.**")),
            "New issues: 1 #311 needs you."
        );
        assert_eq!(
            result_line(table),
            "Issue What I did #311 Tiles flicker Labelled bug"
        );
        assert_eq!(
            preview(&format!("Delete these?\n\n{table}")),
            "Delete these? Issue What I did #311 Tiles flicker Labelled bug"
        );
    }

    #[test]
    fn code_only_is_readable_without_fence_or_language_marker() {
        assert_eq!(
            preview("```rust\nlet answer = 42;\n```"),
            "let answer = 42;"
        );
        assert_eq!(
            preview("Fixed #1261 in `notification_preview`."),
            "Fixed #1261 in notification_preview."
        );
    }

    #[test]
    fn hyperlinks_ansi_osc_and_html_do_not_reach_desktop() {
        assert_eq!(
            preview("\u{1b}]8;;https://private\u{1b}\\Read this\u{1b}]8;;\u{1b}\\ <b>now</b>\u{0}"),
            "Read this now"
        );
    }

    #[test]
    fn long_unicode_results_have_bounded_single_line_previews() {
        let result = preview(&format!("Result:\n{}", "🦀 ".repeat(100_000)));
        assert!(result.chars().count() <= PREVIEW_LIMIT);
        assert!(result.ends_with('…'));
        assert!(!result.contains('\n'));
        assert!(title(&"🦀".repeat(1000)).chars().count() <= TITLE_LIMIT);
    }

    #[test]
    fn a_preview_cuts_its_text_rather_than_its_ending() {
        assert_eq!(
            plain_preview_ending_with("Sign-in\nneeds attention.", "Then run `cagents resume ab`."),
            "Sign-in needs attention. Then run `cagents resume ab`."
        );
        let result =
            plain_preview_ending_with(&"word ".repeat(200), "Then run `cagents resume ab`.");
        assert!(result.chars().count() <= PREVIEW_LIMIT);
        assert!(
            result.ends_with("… Then run `cagents resume ab`."),
            "{result}"
        );
        // Already bounded, so showing it bounds it no further.
        assert_eq!(plain_preview(&result), result);
        assert_eq!(plain_preview_ending_with("", "Then."), "Then.");
        assert_eq!(plain_preview_ending_with("Reason.", ""), "Reason.");
    }

    #[test]
    fn an_automation_waiting_for_the_reader_says_what_for() {
        use crate::notifications::{Event, Evidence, Kind, Target};
        let id = uuid::Uuid::new_v4();
        let mut event = Event {
            target: Target::Automation { id, sequence: 17 },
            source_session: None,
            provider: None,
            directory: None,
            destination: None,
            evidence: Evidence {
                key: format!("automation:{id}:sign-in:firing:1"),
                kind: Kind::Waiting,
            },
            content: None,
        };
        event.validate().unwrap();
        let sign_in = message(&event, false);
        assert_eq!(sign_in.title, "Sign-in needed");
        assert_eq!(sign_in.action, "Open automation");
        assert!(sign_in.needs_input);
        event.evidence.key = format!("automation:{id}:start:firing:1");
        event.validate().unwrap();
        let start = message(&event, false);
        assert_eq!(start.title, "Could not start");
        assert!(start.needs_input);
        event.evidence.key = format!("automation:{id}:skipped:firing:1");
        assert!(event.validate().is_err());
        event.evidence.kind = Kind::Failed;
        event.validate().unwrap();
        let skipped = message(&event, false);
        assert_eq!(skipped.title, "Scheduled run skipped");
        assert_eq!(skipped.action, "Open automation");
        assert!(!skipped.needs_input);
        event.evidence.key += crate::notifications::FAILED_RUN;
        event.validate().unwrap();
        assert_eq!(message(&event, false).title, "Scheduled run failed");
        event.evidence.key = format!("automation:{id}:lifecycle:17");
        assert!(event.validate().is_err());
    }

    #[test]
    fn automation_captions_say_it_paused_and_never_offer_execution() {
        use crate::notifications::{Content, Event, Evidence, Kind, Target};
        let id = uuid::Uuid::new_v4();
        for (kind, caption) in [
            (Kind::AutomationPaused, "Automation paused"),
            (Kind::AutomationBlocked, "Automation paused"),
        ] {
            let event = Event {
                target: Target::Automation { id, sequence: 17 },
                source_session: None,
                provider: None,
                directory: None,
                destination: None,
                evidence: Evidence {
                    key: format!("automation:{id}:lifecycle:17"),
                    kind,
                },
                content: Some(Content {
                    conversation: "PRIVATE_AUTOMATION".into(),
                    preview: "Project closed".into(),
                    request: None,
                }),
            };
            event.validate().unwrap();
            let private = message(&event, false);
            assert_eq!(private.title, caption);
            assert_eq!(private.body, caption);
            assert_eq!(private.action, "Open automation");
            assert!(private.needs_input);
            assert!(!private.title.contains("PRIVATE") && !private.body.contains("Project closed"));
            let rich = message(&event, true);
            assert_eq!(rich.title, "PRIVATE_AUTOMATION");
            assert_eq!(rich.body, format!("{caption}: Project closed"));
            assert_eq!(rich.action, "Open automation");
            assert_eq!(event.evidence.kind.label(), caption);
        }
    }

    #[test]
    fn merged_worktree_presentation_respects_message_previews() {
        use crate::notifications::{Content, Event, MergedWorktree, MergedWorktreeReason};
        let event = Event::merged_worktree(
            MergedWorktree {
                repository: "/repo".into(),
                worktree: "/repo/.worktrees/secret-branch".into(),
                pull_request_repository: "acme/repo".into(),
                number: 42,
                branch: "secret-branch".into(),
                reason: MergedWorktreeReason::UncommittedAndIgnored,
            },
            "fp-1".into(),
            Some(Content {
                conversation: "secret-branch".into(),
                preview:
                    "Uncommitted changes and ignored files (.env) would be discarded if deleted"
                        .into(),
                request: None,
            }),
        );
        event.validate().unwrap();
        let private = message(&event, false);
        assert_eq!(private.title, "acme/repo #42");
        assert_eq!(
            private.body,
            "Merged worktree has uncommitted changes and ignored files"
        );
        assert_eq!(private.action, "Open worktree");
        assert!(!private.needs_input);
        assert!(!private.title.contains("secret-branch"));
        assert!(!private.body.contains(".env"));

        let rich = message(&event, true);
        assert_eq!(rich.title, "secret-branch");
        assert_eq!(
            rich.body,
            "Merged worktree: Uncommitted changes and ignored files (.env) would be discarded if deleted\nacme/repo #42"
        );
        assert_eq!(rich.action, "Open worktree");
        assert!(!rich.needs_input);
    }
}
