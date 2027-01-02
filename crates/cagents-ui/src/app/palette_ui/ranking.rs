//! What a query typed into the palette most likely means.
//!
//! How well a result answers the query comes first, then what kind of result
//! it is: a command, a page of Settings, an open pane, and then a place to
//! go. So typing what a command does and pressing Enter runs the command,
//! rather than opening a channel whose title happens to hold the same word,
//! while a title only one thing has still leads to it.
use super::*;
use crate::search_match::{PreparedQuery, starts_at_boundary};

/// How well a result answers a query, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Quality {
    /// The query is the result's whole name, or another name for it.
    Named,
    /// Every word typed begins a word of the result's.
    Words,
    /// As above, though some word typed only begins one of where the result
    /// is, such as a pane's channel or project, or of a choice it leads to.
    Placed,
    /// Some word typed is only found inside one of the result's.
    Inside,
    /// The query runs together the beginnings of the result's words, as
    /// "newterm" does New terminal's.
    Abbreviated,
}

/// What kind of thing choosing a result does. Results that answer a query
/// equally well are listed in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Command,
    /// A page of Settings.
    Page,
    /// An open pane: a chat, a terminal, a file.
    Pane,
    /// A channel, worktree or folder.
    Place,
    /// Moving the pane in front to a channel. It is named for the channel,
    /// so it stands beneath the channel itself.
    Move,
}

impl Kind {
    pub(super) fn of(message: &Message) -> Self {
        match message {
            Message::Palette(Action::OpenSettingsPage(_)) => Self::Page,
            Message::Palette(Action::FocusPane(_))
            | Message::Slots(slots::Action::Choose { .. }) => Self::Pane,
            Message::Sidebar(SidebarAction::ActivateRow(_)) => Self::Place,
            Message::MovePaneToChannel { .. } => Self::Move,
            _ => Self::Command,
        }
    }
}

/// How a result answers a query, and how prominently: 0 where the name
/// begins with it.
pub(super) type Rating = (Quality, u8);

/// A lowercased query phrase, compiled once to rate many results.
struct Terms<'a> {
    text: &'a str,
    whole: PreparedQuery<'a>,
    words: Vec<PreparedQuery<'a>>,
    letters: Vec<char>,
}

impl<'a> Terms<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            whole: PreparedQuery::new(text),
            words: text.split_whitespace().map(PreparedQuery::new).collect(),
            letters: text.chars().collect(),
        }
    }

    fn rate(&self, name: &str, also: &[&str], choices: &[&str]) -> Option<Rating> {
        if self.text.is_empty() {
            return Some((Quality::Named, 0));
        }
        let title = name.split_once(" · ").map_or(name, |(title, _place)| title);
        if title == self.text || name == self.text {
            return Some((Quality::Named, 0));
        }
        if also.contains(&self.text) || choices.contains(&self.text) {
            return Some((Quality::Named, 1));
        }
        if title.starts_with(self.text) {
            return Some((Quality::Words, 0));
        }
        let begins_word = |query: &PreparedQuery<'_>, text: &str| {
            query
                .contiguous_range(text)
                .map(|range| starts_at_boundary(text, range.start))
        };
        if begins_word(&self.whole, title) == Some(true) {
            return Some((Quality::Words, 1));
        }
        let begins_any = |word: &PreparedQuery<'_>, names: &[&str]| {
            names
                .iter()
                .any(|name| begins_word(word, name) == Some(true))
        };
        let mut quality = Quality::Words;
        let found = self.words.iter().all(|word| {
            if begins_word(word, title) == Some(true) || begins_any(word, also) {
                return true;
            }
            if begins_any(word, choices) {
                quality = quality.max(Quality::Placed);
                return true;
            }
            // Of the whole name, where it is most likely to begin a word.
            let Some(begins) = begins_word(word, name) else {
                return false;
            };
            quality = quality.max(if begins {
                Quality::Placed
            } else {
                Quality::Inside
            });
            true
        });
        if found {
            return Some((quality, 2));
        }
        self.abbreviates(name).then_some((Quality::Abbreviated, 0))
    }

    /// Whether the query is made of the beginnings of some of `name`'s
    /// words, in order.
    fn abbreviates(&self, name: &str) -> bool {
        let length = self.letters.len();
        if !(2..64).contains(&length) {
            return false;
        }
        // Bit `n` of `reached` says the query's first `n` letters were found
        // so far, and of `running` that the last of them is the letter just
        // read, which the next may follow without beginning a word.
        let (mut reached, mut running) = (1_u64, 0_u64);
        let mut begins_word = true;
        for letter in name.chars() {
            let from = running | if begins_word { reached } else { 0 };
            running = 0;
            for (index, _) in self
                .letters
                .iter()
                .enumerate()
                .filter(|(_, expected)| **expected == letter)
            {
                running |= (from >> index & 1) << (index + 1);
            }
            reached |= running;
            if reached >> length & 1 == 1 {
                return true;
            }
            begins_word = !letter.is_alphanumeric();
        }
        false
    }
}

/// How a query matches one of the palette's stripped kind prefixes.
struct Prefixed<'a> {
    prefix: &'static str,
    /// What follows the prefix when the query includes its `:` or a space
    /// after its words; `None` while the query is still a multi-word leading
    /// slice of the prefix such as `"open ch"`.
    rest: Option<Terms<'a>>,
}

impl<'a> Prefixed<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        for (_, prefix) in LABEL_PREFIXES {
            if let Some(rest) = strip_label_prefix_ascii(text, prefix) {
                return Some(Self {
                    prefix,
                    rest: Some(Terms::new(rest)),
                });
            }
        }
        // Only once the query reaches the second word of a prefix such as
        // "open ch" or "focus pane" does it begin narrowing to that kind,
        // leaving single words like "open" or "focus" for commands and titles.
        if text
            .split_once(' ')
            .is_some_and(|(_, after)| !after.trim_start().is_empty())
        {
            for (_, prefix) in LABEL_PREFIXES {
                if prefix.starts_with(text) {
                    return Some(Self { prefix, rest: None });
                }
            }
        }
        None
    }
}

/// A lowercased query, compiled once to rate many results.
pub(super) struct Query<'a> {
    terms: Terms<'a>,
    prefixed: Option<Prefixed<'a>>,
}

impl<'a> Query<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        Self {
            terms: Terms::new(text),
            prefixed: Prefixed::parse(text),
        }
    }

    /// How the result with stripped `prefix` and lowercased `name`, or any of
    /// `also`, answers the query, if it does. The name of one of the `choices`
    /// it leads to counts in full only when all of it is typed. All of them are
    /// lowercased; a pane's or channel's name ends with where it is, after
    /// " · ".
    pub(super) fn rate(
        &self,
        prefix: &str,
        name: &str,
        also: &[&str],
        choices: &[&str],
    ) -> Option<Rating> {
        let direct = self.terms.rate(name, also, choices);
        let prefixed = self
            .prefixed
            .as_ref()
            .filter(|matched| matched.prefix == prefix)
            .and_then(|matched| match &matched.rest {
                Some(rest) if rest.text.is_empty() => Some((Quality::Words, 0)),
                Some(rest) => rest.rate(name, also, choices),
                None => Some((Quality::Placed, 0)),
            });
        match (direct, prefixed) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// Other words for what a result does, lowercased, besides its label's: what
/// people call it who have not read the label.
pub(super) fn other_names(message: &Message) -> &'static [&'static str] {
    match message {
        Message::RunCommand(command) => command_names(*command),
        Message::InspectorToolbar(inspector_toolbar::Action::ViewChanges(_)) => &[
            "diff",
            "review",
            "changes",
            "git diff",
            "source control",
            "commit",
        ],
        Message::ContextSection(context_sections::Action::Commit(_)) => &[
            "commit",
            "git commit",
            "git",
            "stage",
            "source control",
            "save changes",
        ],
        Message::Palette(Action::OpenSettingsPage(page)) => page_names(*page),
        Message::Palette(Action::OpenSettingsFile) => &["config file", "toml", "edit settings"],
        Message::AccountUi(account_ui::Action::OpenPane) => {
            &["accounts", "usage", "limits", "sign in", "log in", "login"]
        }
        Message::ResumeConversation(_) => &[
            "resume",
            "resume conversation",
            "conversation",
            "history",
            "old chats",
            "past chats",
            "find a chat",
            "saved chats",
        ],
        Message::Sidebar(SidebarAction::MarkAllRead) => &["mark read", "clear unread"],
        Message::Sidebar(SidebarAction::NewWorktree { .. }) => {
            &["worktree", "create worktree", "new checkout", "new branch"]
        }
        Message::Sidebar(SidebarAction::RenameChannel(_)) => {
            &["rename", "channel", "rename channel"]
        }
        Message::Sidebar(SidebarAction::DeleteChannel { .. }) => {
            &["delete", "remove channel", "delete channel"]
        }
        Message::Sidebar(SidebarAction::NewBot { .. }) => {
            &["bot", "create bot", "automation", "schedule"]
        }
        Message::NewBrowser => &["browser", "new browser", "web page", "system browser"],
        #[cfg(target_os = "linux")]
        Message::BrowserImport(browser_import_ui::Action::Open) => &[
            "import",
            "cookies",
            "logins",
            "browser logins",
            "import cookies",
        ],
        Message::ChromeUi(chrome_ui::Action::CopyPath(_)) => &["path", "copy folder"],
        Message::ChromeUi(chrome_ui::Action::CloseOthers(_)) => {
            &["close others", "close all others"]
        }
        Message::ChatUi(chat_ui::Action::BranchPicker(..)) => &["fork", "branch chat"],
        Message::Slots(slots::Action::Pick(slots::Pick::Replace(_))) => {
            &["swap", "replace", "change pane", "choose pane", "slot"]
        }
        Message::Slots(slots::Action::Pick(slots::Pick::Add)) => {
            &["add slot", "split", "workspace slot"]
        }
        Message::Slots(slots::Action::OpenInChannel(_)) => {
            &["home", "channel", "worktree", "open in channel"]
        }
        _ => &[],
    }
}

/// The permission mode that allows only what is already allowed, by its name
/// here and by Claude Code's, however that is typed.
pub(super) const ALLOWED_ONLY_NAMES: &[&str] = &[
    "allowed actions only",
    "don't ask",
    "don’t ask",
    "dont ask",
    "dontask",
];

fn command_names(command: Command) -> &'static [&'static str] {
    match command {
        Command::ChatPermissions => &["permissions", "permission mode", "approvals"],
        Command::ChatModel => &["model", "change model", "switch model"],
        Command::ChatAccount => &["account", "change account", "switch account"],
        Command::Dictate => &["voice", "microphone", "speak"],
        Command::ToggleProjects => &["sidebar", "show sidebar", "hide sidebar"],
        Command::FilterAttention => &["attention", "unread", "waiting"],
        Command::NextDecision => &[
            "next decision",
            "next unread",
            "approve",
            "approvals",
            "questions",
            "waiting for me",
        ],
        Command::PreviousDecision => &["previous decision", "previous unread"],
        Command::OpenProject => &["add project", "new project", "open folder"],
        Command::RenamePane => &["rename", "change title"],
        Command::NewThread => &[
            "chat",
            "new chat",
            "agent",
            "new agent",
            "conversation",
            "new conversation",
            "thread",
            "new thread",
        ],
        Command::QuickChat => &["chat anywhere", "ask an agent", "new chat here"],
        Command::ToggleInspector => &["inspector", "details"],
        Command::OpenSettings => &["settings", "preferences", "options", "configuration"],
        Command::CycleWorkspace(crate::workspace::FocusDirection::Right) => &["next workspace"],
        Command::CycleWorkspace(crate::workspace::FocusDirection::Left) => &["previous workspace"],
        Command::ToggleCheckouts => &["checkouts", "show checkouts", "hide checkouts"],
        Command::OpenCandidates => &[
            "candidates",
            "work",
            "work board",
            "board",
            "worktrees",
            "checkouts",
            "branches",
            "pull requests",
        ],
        Command::EndChat => &["stop agent", "kill", "quit chat", "terminate"],
        Command::ReopenPane => &["reopen", "undo close", "restore pane"],
        Command::NewTerminal => &["terminal", "shell", "console", "command line"],
        Command::NewEditor => &["editor", "open editor"],
        Command::GoBack => &["back", "previous location"],
        Command::GoForward => &["forward", "next location"],
        Command::GoToLine => &["line", "goto", "jump to line"],
        Command::NewChannel => &["channel", "create channel"],
        Command::ClonePane => &["clone", "duplicate", "copy pane"],
        Command::CloseFocusedCard => &["close", "close pane", "close tab"],
        Command::FocusProjectSearch => &["search", "find project"],
        Command::SearchFiles => &["search in files", "find in files", "grep"],
        Command::FindInPane => &["find", "search in pane"],
        Command::CyclePaneWidth => &["width", "resize pane"],
        Command::FitPanes => &["fit", "resize panes"],
        _ => &[],
    }
}

/// Every page also answers to "settings", so "settings keyboard" finds the
/// one it names.
fn page_names(page: SettingsCategory) -> &'static [&'static str] {
    match page {
        SettingsCategory::General => &[
            "settings",
            "general",
            "preferences",
            "confirmations",
            "ask before",
        ],
        SettingsCategory::Notifications => &["settings", "alerts", "sounds"],
        SettingsCategory::Appearance => &[
            "settings",
            "theme",
            "dark mode",
            "light mode",
            "status bar",
            "zoom",
        ],
        SettingsCategory::Editor => &["settings", "code font"],
        SettingsCategory::NativeChat => &["settings", "chat settings"],
        SettingsCategory::Inspector => &["settings"],
        SettingsCategory::Terminal => &["settings", "terminal font", "scrollback", "cursor"],
        SettingsCategory::Links => &["settings", "web browser"],
        SettingsCategory::Keyboard => {
            &["settings", "shortcuts", "keyboard shortcuts", "keybindings"]
        }
        SettingsCategory::Accounts => &["settings", "default account"],
        SettingsCategory::Projects => &["settings", "worktrees", "source control"],
        SettingsCategory::Experimental => &["settings", "experiments"],
        SettingsCategory::About => &[
            "settings",
            "version",
            "updates",
            "release notes",
            "reset settings",
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_prefixed_labels_match_with_or_without_space_after_colon() {
        let keyboard = page_names(SettingsCategory::Keyboard);
        for query in [
            "settings: keyboard",
            "settings:keyboard",
            "settings keyboard",
            "keyboard",
        ] {
            assert_eq!(
                Query::new(query).rate("settings: ", "keyboard", keyboard, &[]),
                Some((Quality::Named, 0)),
                "{query}"
            );
        }
        assert_eq!(
            Query::new("settings: keyboard").rate(
                "",
                "open settings",
                command_names(Command::OpenSettings),
                &[],
            ),
            None
        );
        assert_eq!(
            Query::new("settings: keyboard").rate("open channel: ", "keyboard · acme", &[], &[]),
            None
        );

        for (query, prefix, name) in [
            ("open project: acme", "open project: ", "acme"),
            ("open project:acme", "open project: ", "acme"),
            ("open project acme", "open project: ", "acme"),
            ("open channel: main", "open channel: ", "main · acme"),
            ("open channel: main · acme", "open channel: ", "main · acme"),
            ("open worktree: feat", "open worktree: ", "feat · acme"),
            (
                "open worktree: feat · acme",
                "open worktree: ",
                "feat · acme",
            ),
            ("focus pane: notes", "focus pane: ", "notes · main · acme"),
            (
                "focus pane: notes · main · acme",
                "focus pane: ",
                "notes · main · acme",
            ),
        ] {
            assert_eq!(
                Query::new(query).rate(prefix, name, &[], &[]),
                Some((Quality::Named, 0)),
                "{query}"
            );
        }
    }

    #[test]
    fn colon_prefix_and_incremental_typing_match_without_polluting_single_words() {
        assert_eq!(
            Query::new("settings:").rate(
                "settings: ",
                "keyboard",
                page_names(SettingsCategory::Keyboard),
                &[],
            ),
            Some((Quality::Words, 0))
        );
        assert_eq!(
            Query::new("settings:").rate(
                "",
                "open settings",
                command_names(Command::OpenSettings),
                &[],
            ),
            None
        );
        for (query, prefix, name) in [
            ("open ch", "open channel: ", "main · acme"),
            ("open channel", "open channel: ", "main · acme"),
            ("open project", "open project: ", "acme"),
            ("open worktree", "open worktree: ", "feat · acme"),
            ("focus pane", "focus pane: ", "notes · main · acme"),
        ] {
            assert_eq!(
                Query::new(query).rate(prefix, name, &[], &[]),
                Some((Quality::Placed, 0)),
                "{query}"
            );
        }
        // Single words like "open" or "focus" must not pull in unrelated entries
        // solely from their stripped kind prefixes.
        for (query, prefix, name) in [
            ("open", "open channel: ", "main · acme"),
            ("open", "open project: ", "acme"),
            ("open", "open worktree: ", "feat · acme"),
            ("channel", "open channel: ", "main · acme"),
            ("focus", "focus pane: ", "notes · main · acme"),
            ("pane", "focus pane: ", "notes · main · acme"),
        ] {
            assert_eq!(
                Query::new(query).rate(prefix, name, &[], &[]),
                None,
                "{query}"
            );
        }
    }

    #[test]
    fn literal_colons_in_names_remain_searchable() {
        assert_eq!(
            Query::new("localhost:3000").rate(
                "focus pane: ",
                "localhost:3000 · main · acme",
                &[],
                &[],
            ),
            Some((Quality::Named, 0))
        );
        assert_eq!(
            Query::new("focus pane: localhost:3000").rate(
                "focus pane: ",
                "localhost:3000 · main · acme",
                &[],
                &[],
            ),
            Some((Quality::Named, 0))
        );
        assert_eq!(
            Query::new("foo::bar").rate("open channel: ", "foo::bar · acme", &[], &[]),
            Some((Quality::Named, 0))
        );
    }
}
