//! What an approval asks to do, in the parts a card lays out.
//!
//! An approval's title and description are one text, which a phone, the CLI
//! and an older client show as it is. A card needs the parts apart, to draw a
//! change as a change and set a label off from its value, and above all to
//! know when it can't show everything: a person must never take part of a
//! request for all of it. The adapter that read the request states both.

use super::{ChangeKind, Choice, FileChange, Request, RequestKind};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

/// What a card notes on a request Codex marks as one a person has to decide.
pub const PERSON_DECIDES: &str = "Managed checkpoint: a person has to decide each time.";
/// What a card says of a request of a kind this version doesn't know.
pub const UNKNOWN_KIND: &str = "This version of cagents doesn\u{2019}t know this kind of request.";
/// What a card says of a request that another version of cagents holds and
/// that says more than this one can read.
pub const UNREAD_PART: &str = "Another version of cagents runs this chat, and this one can\u{2019}t read everything this request says.";
/// What stands for a message that another version of cagents holds and that
/// says nothing this one can read.
pub const UNREAD_ITEM: &str =
    "Another version of cagents runs this chat, and this one can\u{2019}t show this part of it.";
/// What an answer says of itself when this version doesn't know what it does.
pub const UNKNOWN_ANSWER: &str = "This version of cagents doesn\u{2019}t know this answer.";
/// What the answers to a Codex command that allow or refuse it alone are
/// called: their IDs are their places in Codex's list.
pub const ALLOW_ONCE: &str = "Allow once";
pub const DENY: &str = "Deny";
pub const DENY_AND_STOP: &str = "Deny and stop the turn";
/// What a card says when Codex would change a file in a way this version
/// doesn't know.
pub const UNKNOWN_CHANGE: &str =
    "This version of cagents doesn\u{2019}t know what Codex would do to a file here.";
/// What accepting a file change does when Codex asks for a folder with it.
/// Its protocol leaves open which answers grant the folder, so any that
/// accepts is taken to, for as long as the chat is open.
pub const ACCEPTS_FOLDER: &str = "Codex may keep writing in that folder until this chat closes.";

/// Which way an answer goes, however long it lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answered {
    Allowed,
    Refused,
}

/// The parts of what an approval asks. The request's description still says
/// all of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subject {
    /// Who asks and what for, "Codex wants to run a command".
    pub heading: String,
    /// Why, in the agent's own words. Empty when it gave no reason.
    pub reason: String,
    /// The command to run, or a tool's input, exactly as asked. Empty when
    /// the request is about files or permissions alone.
    pub literal: String,
    /// The file changes the request would apply, each with its patch.
    pub changes: Vec<FileChange>,
    /// What else would happen that the command or the patch doesn't show,
    /// such as "This replaces the whole file.", a sentence each.
    pub notes: Vec<String>,
    /// Facts with a name, such as where a command runs.
    pub details: Vec<Detail>,
    /// What the request leaves out or this version can't show of it, as a
    /// sentence. Empty when the parts above are the whole request.
    pub unshown: String,
    /// A file holding every change in full, on the agent's own device, when
    /// they are too large for the request to carry.
    pub whole: Option<String>,
    /// The action that allows the least: this request alone where the
    /// provider offers that. The only one a card may make its main answer,
    /// so it is what the provider reads the action as, never a guess from
    /// its words. `None` when no action is known to be that.
    pub allows: Option<String>,
    /// The action that refuses this request and nothing more.
    pub refuses: Option<String>,
}

/// A fact about a request, with the name that sets it apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detail {
    pub label: String,
    /// One value to a line.
    pub value: String,
}

/// The facts a line about the request reads too, by the names adapters give
/// them: where a command runs, the folder an agent asks to write anywhere in,
/// the access it asks for, and the host it would reach.
pub const FOLDER: &str = "Folder";
pub const WRITES_IN: &str = "Asks to write in";
pub const ACCESS: &str = "Access";
pub const NETWORK: &str = "Network";

/// Notes on a shell command that runs wherever earlier ones left the shell,
/// or where a subagent works, which can be a worktree of its own.
pub const FOLDER_MOVED: &str = "An earlier command may have changed the folder this runs in.";
pub const FOLDER_OF_SUBAGENT: &str = "A subagent can run this in a folder of its own.";

/// The most patch text a request carries. A request is part of the
/// conversation's state, which every window is sent again as it changes, and
/// nobody reads this much in a card.
pub const MAX_CARRIED_PATCH: usize = 256 * 1024;

/// Said, on the card and at both ends of the description, of a request that
/// was cut to what the conversation's state can hold.
pub const TOO_LONG: &str = "This is too long to show in full here.";

/// Why a card can't draw a file's change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undrawn {
    /// Its patch is too large for the request to carry.
    TooLarge,
    /// The file would change, but the patch shows no line that does, as when
    /// only the last line break differs.
    NothingToShow,
}

impl FileChange {
    /// Why this change can't be drawn from what it carries, or `None` when
    /// its patch shows it. A new or deleted empty file and a file only moved
    /// have no lines to show, and their kind says all there is.
    pub fn undrawn(&self) -> Option<Undrawn> {
        if self.patch_too_large {
            Some(Undrawn::TooLarge)
        } else if self.kind == ChangeKind::Updated && !has_changed_line(&self.diff) {
            Some(Undrawn::NothingToShow)
        } else {
            None
        }
    }
}

/// Whether a patch's hunks add or remove a line.
fn has_changed_line(diff: &str) -> bool {
    let mut in_hunk = false;
    diff.lines().any(|line| {
        in_hunk |= line.starts_with("@@");
        in_hunk && line.starts_with(['+', '-'])
    })
}

/// How [`sent_unknown`] ends, after the agent's name.
const SENT_UNKNOWN: &str = " also sent something this version of cagents doesn\u{2019}t know.";
/// The detail that holds what [`sent_unknown`] speaks of.
const ALSO_SENT: &str = "Also sent";

/// Says that `agent` sent something with a request that this version doesn't
/// know, on the card and in the text of those without one.
pub fn sent_unknown(agent: &str) -> String {
    format!("{agent}{SENT_UNKNOWN}")
}

impl Subject {
    /// Stands for a subject in words this version can't read: the request's
    /// own text, as less than all it asks for.
    pub fn unread(title: &str, description: &str) -> Self {
        Self {
            heading: title.into(),
            literal: description.into(),
            unshown: UNREAD_PART.into(),
            ..Self::default()
        }
    }

    /// Whether the request says more than this version can read.
    pub fn is_unread(&self) -> bool {
        self.unshown.ends_with(UNREAD_PART)
    }

    /// Whether the parts show the whole request. Only then may a card make
    /// allowing it the main answer.
    pub fn is_whole(&self) -> bool {
        self.unshown.is_empty() && self.changes.iter().all(|change| change.undrawn().is_none())
    }

    /// Whether `description` says all the request asks for: nothing is left
    /// out but fields this version doesn't know, and those are in it as they
    /// were sent.
    pub fn is_whole_in(&self, description: &str) -> bool {
        let unshown = match self.unshown.strip_suffix(SENT_UNKNOWN) {
            // Any other sentence comes before the agent's name.
            Some(before) => before.contains(". "),
            None => !self.unshown.is_empty(),
        };
        !unshown
            && self.changes.iter().all(|change| change.undrawn().is_none())
            && self
                .details
                .iter()
                .filter(|detail| detail.label == ALSO_SENT)
                .flat_map(|detail| detail.value.lines())
                .all(|line| description.contains(line.trim()))
    }

    /// Whether the agent itself marks the request as one a person has to
    /// decide, as Codex does, or may do so in a part this version can't read.
    pub fn is_marked_for_a_person(&self) -> bool {
        self.is_unread() || self.notes.iter().any(|note| note == PERSON_DECIDES)
    }

    /// Whether the request says that a person has to answer it: Codex marks it
    /// so, or this version doesn't know what kind of thing Codex asks for.
    pub fn is_for_a_person(&self) -> bool {
        self.is_marked_for_a_person()
            || [UNKNOWN_KIND, UNKNOWN_CHANGE]
                .iter()
                .any(|said| self.unshown.contains(said))
    }

    /// Whether what the parts leave out can be read in [`whole`](Self::whole):
    /// patches too large to carry are, and nothing else is.
    pub fn opens_whole(&self) -> bool {
        self.whole.is_some()
            && self.unshown.is_empty()
            && self
                .changes
                .iter()
                .all(|change| change.undrawn().is_none_or(|why| why == Undrawn::TooLarge))
    }

    /// Adds a named fact, unless it is empty.
    pub fn detail(&mut self, label: &str, value: impl Into<String>) {
        let value = value.into();
        if !value.trim().is_empty() {
            self.details.push(Detail {
                label: label.into(),
                value,
            });
        }
    }

    /// Shows what `agent` sent with a request that this version doesn't know.
    /// It may widen what allowing the request does, so no answer leads then.
    pub fn also_sent(&mut self, agent: &str, unknown: impl Into<String>) {
        let unknown = unknown.into();
        if unknown.trim().is_empty() {
            return;
        }
        self.detail(ALSO_SENT, unknown);
        if !self.unshown.is_empty() {
            self.unshown.push(' ');
        }
        self.unshown.push_str(&sent_unknown(agent));
    }

    /// "Codex wants to edit a file", for the changes it asks to make.
    pub fn wants_changes(agent: &str, changes: &[FileChange]) -> String {
        match changes {
            [change] => {
                let does = match change.kind {
                    ChangeKind::Added => "add",
                    ChangeKind::Deleted => "delete",
                    ChangeKind::Updated => "edit",
                    ChangeKind::Renamed { .. } => "move",
                };
                format!("{agent} wants to {does} a file")
            }
            [] => format!("{agent} wants to change files"),
            changes => format!("{agent} wants to change {} files", changes.len()),
        }
    }
}

/// Leaves out the patches past [`MAX_CARRIED_PATCH`], each file keeping its
/// name and what happens to it. Returns whether any was left out.
pub fn bound(changes: &mut [FileChange]) -> bool {
    let mut left = MAX_CARRIED_PATCH;
    let mut cut = false;
    for change in changes {
        match left.checked_sub(change.diff.len()) {
            Some(rest) => left = rest,
            None => {
                change.diff = String::new();
                change.patch_too_large = true;
                cut = true;
            }
        }
    }
    cut
}

impl Request {
    /// Says that this version can't read everything this request says. What
    /// it can't read may widen what allowing it does.
    pub fn leave_part_unread(&mut self) {
        match &mut self.subject {
            Some(subject) if subject.unshown.is_empty() => subject.unshown = UNREAD_PART.into(),
            Some(subject) => {
                subject.unshown.push(' ');
                subject.unshown.push_str(UNREAD_PART);
            }
            None => {
                self.subject = Some(Box::new(Subject::unread(&self.title, &self.description)));
            }
        }
    }

    /// Whether this request says more than this version can read.
    pub fn is_unread(&self) -> bool {
        self.subject
            .as_ref()
            .is_some_and(|subject| subject.is_unread())
    }

    /// Takes out a subject that wasn't read whole, so that whoever asked this
    /// request knows it for theirs by what it says otherwise.
    pub fn forget_unread_subject(&mut self) {
        self.subject.take_if(|subject| subject.is_unread());
    }

    /// Whether everything this request asks for is in what its card shows.
    /// An approval whose adapter doesn't say is taken as not known.
    pub fn shows_whole(&self) -> bool {
        match (&self.subject, self.kind) {
            (Some(subject), _) => subject.is_whole(),
            (None, kind) => kind != RequestKind::Approval,
        }
    }

    /// Whether the whole request is the person's to answer, so no automation
    /// may, and another agent only to refuse it: one that
    /// [says so](Subject::is_for_a_person). Read from what the request says,
    /// since a chat's helper can be older than this daemon; the conversation
    /// also checks its provider's own reading.
    pub fn only_a_person_answers(&self) -> bool {
        self.subject
            .as_ref()
            .is_some_and(|subject| subject.is_for_a_person())
    }

    /// Whether the agent marks this request as one a person has to decide, so
    /// that no other agent allows it. See [`Subject::is_marked_for_a_person`].
    pub fn is_marked_for_a_person(&self) -> bool {
        self.subject
            .as_ref()
            .is_some_and(|subject| subject.is_marked_for_a_person())
    }

    /// Whether `choice`, one of this request's actions, turns it down, as its
    /// provider reads that action. `None` when the request doesn't say: it is
    /// then neither a refusal nor a yes, and the person's to choose.
    pub fn declined_by(&self, choice: &Choice) -> Option<bool> {
        let id = choice.id.as_str();
        match self.kind {
            RequestKind::Plan => return Some(super::plan_approval_mode(id).is_none()),
            RequestKind::Question | RequestKind::Consent => return Some(super::declines(id)),
            RequestKind::Approval => {}
        }
        // An ACP agent's option IDs are opaque, even when they collide with a
        // known ID, so what the adapter said of the option comes first.
        match choice.description.as_str() {
            super::ACP_REJECT_ONCE_DESCRIPTION => return Some(true),
            super::ACP_ALLOW_ONCE_DESCRIPTION => return Some(false),
            UNKNOWN_ANSWER => return None,
            _ => {}
        }
        if choice
            .description
            .starts_with(super::ACP_LASTING_DESCRIPTION)
        {
            return None;
        }
        if let Some(subject) = &self.subject {
            if subject.refuses.as_deref() == Some(id) {
                return Some(true);
            }
            if subject.allows.as_deref() == Some(id) {
                return Some(false);
            }
        }
        // Codex's own decisions are known by their places in its list, so
        // what the adapter called them says what they are. "Deny and cancel"
        // is an older helper's label for stopping the turn.
        if id.starts_with("decision-") {
            return match choice.label.as_str() {
                DENY | DENY_AND_STOP | "Deny and cancel" => Some(true),
                ALLOW_ONCE => Some(false),
                _ => None,
            };
        }
        if super::declines(id) {
            return Some(true);
        }
        matches!(id, "allow" | "accept" | "grant-turn").then_some(false)
    }

    /// Which way `choice`, one of this request's actions, answers it, where
    /// the adapter's own words settle that: a lasting answer too, which
    /// [`Self::declined_by`] leaves to the person. `None` for one this version
    /// doesn't know, and for one that only its agent has words for, since the
    /// two can't be told apart from those.
    pub fn answered_by(&self, choice: &Choice) -> Option<Answered> {
        match self.declined_by(choice) {
            Some(true) => return Some(Answered::Refused),
            Some(false) => return Some(Answered::Allowed),
            None => {}
        }
        let (label, terms) = (choice.label.as_str(), choice.description.as_str());
        // Whatever its ID is, which can be its agent's.
        if terms == UNKNOWN_ANSWER {
            return None;
        }
        // The adapter says more of an option it named itself. The name of any
        // other is its agent's, which can call either answer anything.
        if let Some(more) = terms.strip_prefix(super::ACP_LASTING_DESCRIPTION) {
            return match label {
                super::ALLOW_AND_REMEMBER if !more.is_empty() => Some(Answered::Allowed),
                super::DENY_AND_REMEMBER if !more.is_empty() => Some(Answered::Refused),
                _ => None,
            };
        }
        match choice.id.as_str() {
            "acceptForSession"
            | "grant-session"
            | "allow_session"
            | super::ALLOW_TOOL_IN_CHAT
            | super::ALLOW_TOOL_ALWAYS => Some(Answered::Allowed),
            // The terms of one that isn't known are as Codex sent them.
            id if id.starts_with("decision-") => {
                let allows =
                    label.starts_with("Allow ") || label.starts_with(super::ALLOW_AND_REMEMBER);
                if allows && terms.starts_with("Allows ") {
                    Some(Answered::Allowed)
                } else if label.starts_with(super::DENY_AND_REMEMBER)
                    && terms.starts_with("Refuses ")
                {
                    Some(Answered::Refused)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Whether the description, which is all that some read, is only part of
    /// the request.
    pub fn is_cut(&self) -> bool {
        self.description.starts_with(TOO_LONG)
            || self
                .subject
                .as_ref()
                .is_some_and(|subject| subject.changes.iter().any(|change| change.patch_too_large))
    }

    /// The answers in the order a card gives them: the narrowest yes, then
    /// the no beside it, then what covers more, then any other way to refuse.
    /// `None` when the request doesn't say which answers those are.
    pub fn answers_in_order(&self) -> Option<Vec<&Choice>> {
        let subject = self.subject.as_ref()?;
        let place = |choice: &Choice| {
            if subject.allows.as_ref() == Some(&choice.id) {
                0
            } else if subject.refuses.as_ref() == Some(&choice.id) {
                1
            } else if super::declines(&choice.id) || choice.label.starts_with("Deny") {
                3
            } else {
                2
            }
        };
        let mut ordered: Vec<_> = self.actions.iter().collect();
        ordered.sort_by_key(|choice| place(choice));
        Some(ordered)
    }

    /// The action a card may make its main answer: the one that allows the
    /// least, and only while the card shows all that it would allow.
    pub fn main_answer(&self) -> Option<&Choice> {
        let subject = self.subject.as_ref().filter(|subject| subject.is_whole())?;
        self.actions
            .iter()
            .find(|choice| subject.allows.as_ref() == Some(&choice.id))
    }
}

/// `text` with every character that would hide in it, or turn it around,
/// written out as its code: `rm \u{202e}txt.sh`. What a person is asked to
/// allow must not hold something they can't see. Line breaks, tabs and the
/// joiners that shape emoji and scripts other than Latin stay.
pub fn spelled_out(text: &str) -> Cow<'_, str> {
    let hidden = |previous: Option<char>, character: char, next: Option<char>| match character {
        '\r' => next != Some('\n'),
        '\u{200c}' | '\u{200d}' | '\u{fe0e}' | '\u{fe0f}' => {
            previous.is_none_or(|previous| previous.is_ascii())
        }
        '\u{2028}' | '\u{2029}' => true,
        character => crate::notifications::presentation::hides(character),
    };
    let mut previous = None;
    let mut characters = text.chars().peekable();
    let mut shown: Option<String> = None;
    let mut at = 0;
    while let Some(character) = characters.next() {
        if hidden(previous, character, characters.peek().copied()) {
            shown
                .get_or_insert_with(|| text[..at].to_owned())
                .extend(character.escape_unicode());
        } else if let Some(shown) = &mut shown {
            shown.push(character);
        }
        at += character.len_utf8();
        previous = Some(character);
    }
    shown.map_or(Cow::Borrowed(text), Cow::Owned)
}

/// Whether `terms` tell the person something `label` doesn't: a line under
/// the answers only repeats a button otherwise.
pub fn says_more(label: &str, terms: &str) -> bool {
    // Match the ACP adapter's spelling rules. A symbol such as ≠ can
    // change a label's meaning even when every word stays the same.
    let plain = |text: &str| text.trim().trim_end_matches(['.', '!']).to_lowercase();
    let terms = plain(terms);
    if terms.is_empty() {
        return false;
    }
    let label = plain(label);
    if terms == label {
        return false;
    }
    // Only the adapter's plain one-time labels say enough. An agent can
    // call a lasting permission “Allow once, never remember”.
    match label.as_str() {
        "allow once" => terms != plain(super::ACP_ALLOW_ONCE_DESCRIPTION),
        "deny" => terms != plain(super::ACP_REJECT_ONCE_DESCRIPTION),
        _ => true,
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;
    use crate::chat::LineOrigin;

    fn change(kind: ChangeKind, diff: &str) -> FileChange {
        FileChange {
            path: "/work/src/a.rs".into(),
            kind,
            diff: diff.into(),
            lines: LineOrigin::File,
            patch_too_large: false,
        }
    }

    fn asks(changes: Vec<FileChange>) -> Subject {
        Subject {
            heading: "Codex wants to edit a file".into(),
            changes,
            ..Subject::default()
        }
    }

    #[test]
    fn a_subject_is_whole_only_when_every_change_is_drawn() {
        let edit = change(ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n");
        assert!(asks(vec![edit.clone()]).is_whole());
        assert!(asks(vec![change(ChangeKind::Added, "")]).is_whole());
        assert!(asks(vec![change(ChangeKind::Deleted, "")]).is_whole());
        let mut large = edit.clone();
        large.patch_too_large = true;
        assert_eq!(large.undrawn(), Some(Undrawn::TooLarge));
        assert!(!asks(vec![edit.clone(), large]).is_whole());
        // An update that shows no changed line is still a change.
        for diff in ["", "--- a\n+++ b\n", "@@ -1 +1 @@\n a\n"] {
            let unseen = change(ChangeKind::Updated, diff);
            assert_eq!(unseen.undrawn(), Some(Undrawn::NothingToShow), "{diff:?}");
            assert!(!asks(vec![unseen]).is_whole());
        }
        let mut unsaid = asks(vec![edit]);
        unsaid.unshown = "Muse didn't say what it would change.".into();
        assert!(!unsaid.is_whole());
    }

    #[test]
    fn patches_past_the_bound_are_named_and_not_shown_in_part() {
        let half = "+".repeat(MAX_CARRIED_PATCH / 2 + 1);
        let mut subject = asks(vec![
            change(ChangeKind::Updated, &half),
            change(ChangeKind::Updated, &half),
            change(ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n"),
        ]);
        assert!(bound(&mut subject.changes));
        assert_eq!(subject.changes.len(), 3);
        assert_eq!(subject.changes[0].diff, half);
        assert!(subject.changes[1].patch_too_large);
        assert_eq!(subject.changes[1].diff, "");
        assert!(!subject.changes[2].patch_too_large);
        assert!(!subject.is_whole());
    }

    #[test]
    fn only_oversized_patches_can_be_read_elsewhere() {
        let mut large = change(ChangeKind::Updated, "");
        large.patch_too_large = true;
        let mut subject = asks(vec![large]);
        assert!(!subject.opens_whole());
        subject.whole = Some("/var/lib/change.diff".into());
        assert!(subject.opens_whole());
        subject.unshown = "One file is missing.".into();
        assert!(!subject.opens_whole());
    }

    #[test]
    fn the_no_stands_beside_the_narrowest_yes() {
        let choice = |id: &str, label: &str| Choice {
            id: id.into(),
            label: label.into(),
            description: String::new(),
        };
        let edit = change(ChangeKind::Updated, "@@ -1 +1 @@\n-a\n+b\n");
        let mut request = Request {
            kind: RequestKind::Approval,
            id: "ask".into(),
            title: "Command approval".into(),
            description: String::new(),
            fields: Vec::new(),
            actions: vec![
                choice("decision-0", "Deny and stop the turn"),
                choice("decision-1", "Always allow \u{201c}git push\u{201d}"),
                choice("decision-2", "Allow once"),
                choice("decision-3", "Deny"),
            ],
            subject: Some(Box::new(Subject {
                allows: Some("decision-2".into()),
                refuses: Some("decision-3".into()),
                ..asks(vec![edit])
            })),
        };
        let order: Vec<_> = request
            .answers_in_order()
            .unwrap()
            .iter()
            .map(|choice| choice.id.as_str())
            .collect();
        assert_eq!(
            order,
            ["decision-2", "decision-3", "decision-1", "decision-0"]
        );
        assert_eq!(request.main_answer().unwrap().id, "decision-2");
        // What isn't shown whole has no main answer, and neither has a
        // request that doesn't say what its answers do.
        request.subject.as_mut().unwrap().unshown = "Something is missing.".into();
        assert!(request.main_answer().is_none());
        request.subject = None;
        assert!(request.main_answer().is_none());
        assert!(request.answers_in_order().is_none());
    }

    #[test]
    fn hidden_characters_are_written_out() {
        assert_eq!(spelled_out("rm \u{202e}txt.sh"), "rm \\u{202e}txt.sh");
        assert_eq!(spelled_out("a\u{1b}[2Kb"), "a\\u{1b}[2Kb");
        assert_eq!(spelled_out("safe\rrm -rf"), "safe\\u{d}rm -rf");
        assert_eq!(spelled_out("ls\u{200d}"), "ls\\u{200d}");
        // What only shapes the text around it stays.
        for plain in ["a\r\nb\tc\n", "\u{2764}\u{fe0f}", "\u{645}\u{200c}\u{647}"] {
            assert!(matches!(spelled_out(plain), Cow::Borrowed(same) if same == plain));
        }
    }

    #[test]
    fn terms_are_shown_only_when_they_say_more_than_their_answer() {
        assert!(!says_more("Allow once", ""));
        assert!(!says_more("Allow once", "Allow once."));
        let once = crate::chat::ACP_ALLOW_ONCE_DESCRIPTION;
        assert!(!says_more("Allow once", once));
        assert!(!says_more("  ALLOW ONCE! ", once));
        assert!(says_more("≠ Allow once", once));
        assert!(says_more("Allow once?", once));
        // An agent's own words for the answer don't say what it does.
        assert!(says_more("Yes, go ahead", once));
        assert!(says_more("Refuse this time", once));
        assert!(says_more("Do not allow once", once));
        let refuses = crate::chat::ACP_REJECT_ONCE_DESCRIPTION;
        assert!(!says_more("Deny!", refuses));
        assert!(says_more("Always deny", refuses));
        assert!(says_more("Deny forever", refuses));
        let lasting = crate::chat::ACP_LASTING_DESCRIPTION;
        for label in [
            "Allow once, never remember",
            "Don't always allow",
            "Just this session",
            "Allow once",
            "Deny",
        ] {
            assert!(says_more(label, lasting), "{label}");
        }
        assert!(!says_more(lasting, lasting));
        assert!(says_more("🚫 Remembered after this request", lasting));
        assert!(says_more("Always allow", "Allows cargo test in this chat."));
    }

    /// An answer that lasts goes with the yes or the no it widens, but only by
    /// the adapter's own words for it, never by an agent's.
    #[test]
    fn an_answer_goes_with_a_yes_or_a_no_only_by_the_adapters_words() {
        use Answered::{Allowed, Refused};
        let lasting = crate::chat::ACP_LASTING_DESCRIPTION;
        let named = format!("{lasting}. Agent doesn\u{2019}t say what this covers.");
        let request = |kind| Request {
            kind,
            id: "req".into(),
            title: "Approval".into(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        };
        for (id, label, terms, way) in [
            ("allow", ALLOW_ONCE, "", Some(Allowed)),
            ("deny", DENY, "", Some(Refused)),
            ("decision-3", DENY_AND_STOP, "", Some(Refused)),
            ("option", "Always allow", &named, Some(Allowed)),
            ("option", "Always deny", &named, Some(Refused)),
            ("option", "Always allow", lasting, None),
            ("option", "Always allow every edit", lasting, None),
            ("allow_session", "Allow in this chat", UNKNOWN_ANSWER, None),
            ("decision-4", "Always allow", "expires: true", None),
            ("decision-4", "Accept for folder", UNKNOWN_ANSWER, None),
            ("later", "Allow for the day", "Allows it for the day.", None),
        ] {
            let choice = Choice {
                id: id.into(),
                label: label.into(),
                description: terms.into(),
            };
            let request = request(RequestKind::Approval);
            assert_eq!(request.answered_by(&choice), way, "{label}: {terms}");
        }
        let approves = Choice {
            id: "approve:acceptEdits".into(),
            label: "Approve and accept edits automatically".into(),
            description: String::new(),
        };
        let plan = request(RequestKind::Plan);
        assert_eq!(plan.answered_by(&approves), Some(Allowed));
    }

    #[test]
    fn declined_by_reads_opaque_provider_choices_by_adapter_terms() {
        let choice = |id: &str, label: &str, description: &str| Choice {
            id: id.into(),
            label: label.into(),
            description: description.into(),
        };
        let approval = Request {
            kind: RequestKind::Approval,
            id: "req".into(),
            title: "Approval".into(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        };

        // ACP lasting options never read as refusals even when their opaque
        // optionId collides with a decline ID like "cancel" or "deny".
        assert_eq!(
            approval.declined_by(&choice(
                "cancel",
                "Always allow",
                crate::chat::ACP_LASTING_DESCRIPTION,
            )),
            None
        );
        assert_eq!(
            approval.declined_by(&choice(
                "deny",
                crate::chat::ALLOW_AND_REMEMBER,
                &format!(
                    "{}. Agent doesn\u{2019}t say what this covers.",
                    crate::chat::ACP_LASTING_DESCRIPTION
                ),
            )),
            None
        );
        assert_eq!(
            approval.declined_by(&choice(
                "reject_forever",
                crate::chat::DENY_AND_REMEMBER,
                crate::chat::ACP_LASTING_DESCRIPTION,
            )),
            None
        );
        assert_eq!(
            approval.declined_by(&choice(
                "always_refuse",
                "Always refuse",
                crate::chat::ACP_REJECT_ONCE_DESCRIPTION,
            )),
            Some(true)
        );
        assert_eq!(
            approval.declined_by(&choice(
                "cancel",
                "Deny",
                crate::chat::ACP_ALLOW_ONCE_DESCRIPTION,
            )),
            Some(false)
        );

        // Codex positional decisions including cancel (current and older helper labels).
        assert_eq!(
            approval.declined_by(&choice("decision-0", ALLOW_ONCE, "")),
            Some(false)
        );
        assert_eq!(
            approval.declined_by(&choice("decision-1", DENY, "")),
            Some(true)
        );
        assert_eq!(
            approval.declined_by(&choice("decision-2", DENY_AND_STOP, "")),
            Some(true)
        );
        assert_eq!(
            approval.declined_by(&choice("decision-3", "Deny and cancel", "")),
            Some(true)
        );
        assert_eq!(
            approval.declined_by(&choice(
                "decision-4",
                "Always deny example.com",
                "Remembers it.",
            )),
            None
        );
    }
}
