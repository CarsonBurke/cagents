//! Which running step a pending approval is about.
//!
//! A request doesn't name its step. What it asks to run or change is the same
//! text the step carries, so the two are matched by that, and only where one
//! running step alone fits. A lone running step that holds no text to compare
//! is taken for the one, but never against its own words, nor while others may
//! run outside the part of the conversation that is loaded. A step that merely
//! might be the one says nothing: while several run at once, naming the wrong
//! one is worse than leaving it to the line that closes the conversation.

use super::*;
use crate::agent::ActivityState;
use crate::sidebar::AttentionState;

/// The steps of the agent's own that its pending approvals are about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct AskedSteps {
    /// By item.
    known: Arc<[String]>,
    /// An approval names no step, and only one runs, whose text doesn't say
    /// otherwise, so that is the one.
    only_running: bool,
}

impl AskedSteps {
    pub(super) fn read(snapshot: &Snapshot, provider: Provider) -> Self {
        let mut approvals = snapshot
            .requests
            .iter()
            .filter(|request| request.wait() == ActivityState::Approval)
            .peekable();
        // What runs last may be past the loaded window.
        if approvals.peek().is_none() || snapshot.has_later {
            return Self::default();
        }
        let running: Vec<&chat::Item> = snapshot
            .items
            .iter()
            .map(Arc::as_ref)
            .filter(|item| item.content.status() == Some(chat::ToolStatus::Running))
            .collect();
        let mut known = Vec::new();
        let mut unknown = false;
        for request in approvals {
            let subject = request.subject.as_deref();
            let own = subject.map(|subject| asks_itself(subject, provider));
            let fit: Vec<_> = running
                .iter()
                .map(|item| subject.and_then(|subject| fits(subject, &item.content, provider)))
                .collect();
            let mut fitting = running
                .iter()
                .zip(&fit)
                .filter(|(_, fit)| own == Some(true) && **fit == Some(true));
            match (fitting.next(), fitting.next()) {
                (Some((step, _)), None) => known.push(step.id.clone()),
                // Whose request this is isn't known either, unless there is
                // nobody else.
                _ => {
                    unknown |= (own.unwrap_or(true) || snapshot.subagents.is_empty())
                        && !fit.contains(&Some(false));
                }
            }
        }
        Self {
            known: known.into(),
            only_running: unknown && running.len() == 1,
        }
    }
}

/// Whether the agent itself asks, rather than one of its subagents, whose
/// steps are in a transcript of their own.
fn asks_itself(subject: &chat::Subject, provider: Provider) -> bool {
    // Requests call it by its first name.
    let name = match provider {
        Provider::Claude => "Claude",
        provider => provider.label(),
    };
    subject
        .heading
        .strip_prefix(name)
        .is_some_and(|wants| wants.starts_with(" wants ") || wants.starts_with(" asks "))
}

/// Whether `subject` asks for exactly what the step `content` does, or `None`
/// where the two hold nothing to compare.
fn fits(subject: &chat::Subject, content: &ItemContent, provider: Provider) -> Option<bool> {
    let literal = subject.literal.trim();
    match content {
        ItemContent::Command { .. } if !subject.changes.is_empty() => Some(false),
        ItemContent::Command {
            command, action, ..
        } => {
            // Other providers' reads and searches carry a summary in the
            // command's place.
            let verbatim = *action == chat::CommandAction::Run || provider == Provider::Codex;
            let same = command.trim() == literal;
            (!literal.is_empty() && (same || verbatim)).then_some(same)
        }
        // A step can say what it changes only once it has.
        ItemContent::Changes { changes, .. } if changes.is_empty() => None,
        // A request can leave out patches the step carries, but no file.
        ItemContent::Changes { changes, .. } if !subject.changes.is_empty() => Some(
            changes.len() == subject.changes.len()
                && changes
                    .iter()
                    .zip(&subject.changes)
                    .all(|(done, asked)| done.path == asked.path && done.kind == asked.kind),
        ),
        ItemContent::Changes { .. } => (!literal.is_empty()).then_some(false),
        ItemContent::Tool { input, .. } if !literal.is_empty() => {
            serde_json::from_str::<serde_json::Value>(input)
                .ok()
                .map(|input| chat::readable::value(&input).trim() == literal)
        }
        _ => None,
    }
}

impl Runtime {
    /// The steps that wait for the person's permission, by item. A card for
    /// other agents' work says only how that goes.
    pub(super) fn steps_asked_about(&self) -> Vec<String> {
        if self.snapshot.requests.is_empty() || self.disconnected {
            return Vec::new();
        }
        self.asked_steps()
            .known
            .iter()
            .filter(|step| !self.is_coordination_card(step))
            .cloned()
            .collect()
    }

    /// Whether an approval that names no step can only be about the one that
    /// runs.
    pub(super) fn asks_for_only_running(&self) -> bool {
        self.asked_steps().only_running
    }

    /// What the person is waited on for by the running step `item` of the
    /// agent's own.
    pub(super) fn step_wait(&self, item: &chat::Item) -> Option<AttentionState> {
        if self.snapshot.requests.is_empty()
            || item.content.status() != Some(chat::ToolStatus::Running)
        {
            return None;
        }
        if self.steps_asked_about().contains(&item.id) {
            return Some(AttentionState::Approval);
        }
        self.wait_on_newest_row().filter(|_| {
            self.snapshot
                .items
                .last()
                .is_some_and(|newest| newest.id == item.id)
        })
    }

    fn is_coordination_card(&self, item: &str) -> bool {
        self.cache
            .get(item)
            .and_then(|cached| cached.coordination.as_deref())
            .is_some_and(coordination::Coordinated::is_card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(id: &str, content: ItemContent) -> Arc<chat::Item> {
        Arc::new(chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            content,
            started_at: None,
            at: None,
        })
    }

    fn command(id: &str, command: &str) -> Arc<chat::Item> {
        step(
            id,
            ItemContent::Command {
                label: String::new(),
                command: command.into(),
                working_directory: String::new(),
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Running,
                exit_code: None,
                duration_ms: None,
                output: String::new(),
            },
        )
    }

    fn change(path: &str, diff: &str) -> chat::FileChange {
        chat::FileChange {
            path: path.into(),
            kind: chat::ChangeKind::Updated,
            diff: diff.into(),
            lines: chat::LineOrigin::File,
            patch_too_large: false,
        }
    }

    fn asks(heading: &str, literal: &str, changes: Vec<chat::FileChange>) -> chat::Request {
        chat::Request {
            kind: chat::RequestKind::Approval,
            id: format!("{heading} {literal}"),
            title: heading.into(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: Some(Box::new(chat::Subject {
                heading: heading.into(),
                literal: literal.into(),
                changes,
                ..chat::Subject::default()
            })),
        }
    }

    /// The steps `requests` are about among `items`, and whether the only
    /// running one stands in for a step that isn't known.
    fn asked(
        provider: Provider,
        items: &[Arc<chat::Item>],
        requests: Vec<chat::Request>,
    ) -> (Vec<String>, bool) {
        let snapshot = Snapshot {
            items: items.to_vec(),
            requests,
            ..Snapshot::default()
        };
        let asked = AskedSteps::read(&snapshot, provider);
        (asked.known.to_vec(), asked.only_running)
    }

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn an_approval_is_matched_to_the_one_step_it_is_about() {
        let items = [
            command("build", "make build"),
            step(
                "edit",
                ItemContent::Changes {
                    changes: vec![change("src/a.rs", "@@ -1 +1 @@\n-a\n+b\n")],
                    status: chat::ToolStatus::Running,
                },
            ),
            step(
                "fetch",
                ItemContent::Tool {
                    name: "WebFetch".into(),
                    input: r#"{"url":"https://example.com","prompt":"Read it"}"#.into(),
                    output: String::new(),
                    status: chat::ToolStatus::Running,
                },
            ),
            command("test", "make test"),
        ];
        let input = serde_json::json!({ "url": "https://example.com", "prompt": "Read it" });
        for (request, step) in [
            (
                asks("Claude wants to run a command", "make build\n", Vec::new()),
                "build",
            ),
            (
                // The patch was too large for the request.
                asks(
                    "Claude wants to edit a file",
                    "",
                    vec![change("src/a.rs", "")],
                ),
                "edit",
            ),
            (
                asks(
                    "Claude wants to use WebFetch",
                    &chat::readable::value(&input),
                    Vec::new(),
                ),
                "fetch",
            ),
        ] {
            assert_eq!(
                asked(Provider::Claude, &items, vec![request]),
                (ids(&[step]), false)
            );
        }
        let build = asks("Codex wants to run a command", "make build", Vec::new());
        assert_eq!(
            asked(Provider::Codex, &items, vec![build]),
            (ids(&["build"]), false)
        );
    }

    #[test]
    fn a_step_that_only_might_be_the_one_is_not_named() {
        let wants = "Claude wants to run a command";
        let nothing = (Vec::new(), false);
        // The same command runs twice.
        let twice = [command("one", "make"), command("two", "make")];
        assert_eq!(
            asked(
                Provider::Claude,
                &twice,
                vec![asks(wants, "make", Vec::new())]
            ),
            nothing
        );
        // None of several running steps says what was asked.
        let several = [command("one", "make"), command("two", "ls")];
        assert_eq!(
            asked(
                Provider::Claude,
                &several,
                vec![asks(wants, "rm -r build", Vec::new())]
            ),
            nothing
        );
        // Nor does the only one that runs, whose words are other ones.
        assert_eq!(
            asked(
                Provider::Claude,
                &several[..1],
                vec![asks(wants, "rm -r build", Vec::new())]
            ),
            nothing
        );
        let edit = vec![change("src/a.rs", "")];
        assert_eq!(
            asked(
                Provider::Claude,
                &several[..1],
                vec![asks("Claude wants to edit a file", "", edit)]
            ),
            nothing
        );
    }

    #[test]
    fn the_only_running_step_stands_in_unless_its_words_differ() {
        // Claude's searches carry a summary, which isn't what it asks for.
        let mut search = command("search", "TODO in src");
        if let ItemContent::Command { action, .. } = &mut Arc::make_mut(&mut search).content {
            *action = chat::CommandAction::Search;
        }
        let request = asks("Claude wants to use Grep", "pattern: TODO", Vec::new());
        let lone = [search];
        assert_eq!(
            asked(Provider::Claude, &lone, vec![request.clone()]),
            (Vec::new(), true)
        );
        // Codex's are the commands themselves.
        let asks_codex = asks("Codex wants to run a command", "rg FIXME", Vec::new());
        assert_eq!(
            asked(Provider::Codex, &lone, vec![asks_codex]),
            (Vec::new(), false)
        );
    }

    /// The window can end before the steps that run now.
    #[test]
    fn no_step_is_named_while_later_ones_are_not_loaded() {
        let request = asks("Claude wants to run a command", "make", Vec::new());
        let mut snapshot = Snapshot {
            items: vec![command("one", "make")],
            requests: vec![request],
            ..Snapshot::default()
        };
        let read = |snapshot: &Snapshot| AskedSteps::read(snapshot, Provider::Claude);
        assert_eq!(read(&snapshot).known.to_vec(), ids(&["one"]));
        snapshot.has_later = true;
        assert_eq!(read(&snapshot), AskedSteps::default());
    }
}
