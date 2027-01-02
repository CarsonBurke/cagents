//! What a person typed into the window and hasn't sent.
//!
//! The window's store has it too, up to two seconds later. Here it is on disk
//! within a tenth of a second.

use super::*;
use crate::model::UnsentText;

/// What is typed outside the chats.
pub(super) const UNSENT: &str = "window.unsent";
/// The last of [`UNSENT`] that gave way to something written later although
/// nothing else had it. Offered where it was typed until used or expired.
pub(super) const UNSENT_ASIDE: &str = "window.unsent.aside";

/// What was handed over last, to hand over only what changed.
#[derive(Default)]
pub(in crate::app) struct Typed {
    unsent: Option<UnsentText>,
    /// The [`digest`] of what the window's store has, while that isn't what
    /// the window took over from the process before.
    stored: Option<String>,
    /// What is typed outside the chats as it was last looked at, if that was
    /// since it was handed over.
    looked_at: Option<UnsentText>,
    /// Non-expired [`UNSENT_ASIDE`] entry, if any.
    aside: Option<Aside<UnsentText>>,
}

#[derive(serde::Serialize)]
struct Outside<'a> {
    /// See [`cagents_window_store::Carried`].
    unsent: bool,
    text: &'a UnsentText,
    /// The [`digest`] of what the window was last saved with.
    saved: String,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct FoundOutside {
    text: UnsentText,
    saved: String,
}

pub(super) fn digest(value: &impl serde::Serialize) -> String {
    let json = serde_json::to_vec(value).unwrap_or_default();
    crate::digest::sha256_hex(json)
}

impl State {
    /// Has `workspace`, as the window's store has it, say what was carried.
    pub(in crate::app) fn put_back_typed(&mut self, workspace: &mut WorkspaceState) {
        let mut aside = self.take_aside::<UnsentText>(CarriedKey::Window, UNSENT_ASIDE);
        let was_saved = self.found.was_saved(CarriedKey::Window, UNSENT);
        let stored = digest(&workspace.unsent_text);
        match self.found.take::<FoundOutside>(CarriedKey::Window, UNSENT) {
            Some((found, false)) => {
                workspace.unsent_text = found.text;
                self.typed.unsent = Some(workspace.unsent_text.clone());
            }
            // What the store has instead was written later.
            Some((_, true)) if was_saved => {}
            Some((found, true)) if found.saved == stored => {
                workspace.unsent_text = found.text;
            }
            // The store had it, or there is nothing to keep.
            Some((found, true))
                if found.text.is_empty()
                    || found.text == workspace.unsent_text
                    || found.saved == digest(&found.text) => {}
            Some((found, true)) => {
                if let Some(at) = self.set_aside(CarriedKey::Window, UNSENT_ASIDE, &found.text) {
                    aside = Some(Aside {
                        draft: true,
                        gave_way_at_unix_ms: at,
                        text: found.text,
                    });
                }
            }
            None => self.typed.unsent = Some(workspace.unsent_text.clone()),
        }
        self.typed.aside = aside;
        self.typed.stored = Some(stored);
        if self.typed.unsent.is_none() {
            self.typed.looked_at = Some(workspace.unsent_text.clone());
        }
    }

    pub(super) fn has_typed_aside(&self) -> bool {
        self.typed.aside.is_some()
    }

    pub(super) fn unsent_aside(&self) -> Option<&UnsentText> {
        self.typed.aside.as_ref().map(|aside| &aside.text)
    }

    pub(super) fn forget_consumed_quick_chat_aside(
        &mut self,
        prompt: &cagents_ui_composer::history::Prompt,
    ) -> bool {
        let matches = self
            .typed
            .aside
            .as_ref()
            .and_then(|aside| aside.text.chat.as_ref())
            .and_then(chat_ui::composer_box::quick_chat_aside_prompt)
            .is_some_and(|aside| {
                aside.text.trim_end_matches('\n') == prompt.text.trim_end_matches('\n')
                    && aside.attachments == prompt.attachments
            });
        if !matches {
            return false;
        }
        if let Some(aside) = &mut self.typed.aside {
            aside.text.chat = None;
            aside.text.chat_picture = None;
        }
        self.persist_or_forget_unsent_aside();
        true
    }

    pub(in crate::app) fn forget_unsent_aside_merge(
        &mut self,
        key: &crate::github::PullRequestKey,
    ) {
        let Some(aside) = &mut self.typed.aside else {
            return;
        };
        let before = aside.text.merges.len();
        aside.text.merges.retain(|unsent| {
            !(unsent.pull_request.number == key.number
                && unsent
                    .pull_request
                    .repository
                    .same_repository(&key.repository))
        });
        if aside.text.merges.len() != before {
            self.persist_or_forget_unsent_aside();
        }
    }

    pub(in crate::app) fn forget_merged_unsent_asides(
        &mut self,
        seen: &crate::pull_request_observations::Observations,
    ) {
        let Some(aside) = &mut self.typed.aside else {
            return;
        };
        let before = aside.text.merges.len();
        aside
            .text
            .merges
            .retain(|unsent| !seen.has_merged(&unsent.pull_request));
        if aside.text.merges.len() != before {
            self.persist_or_forget_unsent_aside();
        }
    }

    fn persist_or_forget_unsent_aside(&mut self) {
        let clear = self
            .typed
            .aside
            .as_ref()
            .is_none_or(|aside| aside.text.is_empty());
        if clear {
            self.typed.aside = None;
            self.set::<()>(CarriedKey::Window, UNSENT_ASIDE, None);
            return;
        }
        if let Some(aside) = &self.typed.aside {
            self.rewrite_aside(
                CarriedKey::Window,
                UNSENT_ASIDE,
                aside.gave_way_at_unix_ms,
                &aside.text,
            );
        }
    }

    /// Hands over what the snapshot of the window being made has of it, so
    /// that the snapshot can say so. `saved` is the one before.
    pub(in crate::app) fn carry_snapshot(&mut self, unsent: &UnsentText, saved: &WorkspaceState) {
        self.typed.looked_at = None;
        self.carry_unsent(unsent, saved);
        self.typed.stored = None;
    }

    fn carry_unsent(&mut self, text: &UnsentText, saved: &WorkspaceState) {
        if self.typed.unsent.as_ref() != Some(text) {
            let outside = Outside {
                unsent: !text.is_empty(),
                text,
                saved: (self.typed.stored.clone()).unwrap_or_else(|| digest(&saved.unsent_text)),
            };
            self.set(CarriedKey::Window, UNSENT, Some(&outside));
            self.typed.unsent = Some(text.clone());
        }
    }
}

impl Cagents {
    pub(super) fn carry_typed(&mut self) {
        if let Some(text) = self.carried.typed.looked_at.take() {
            self.carried.carry_unsent(&text, &self.durable);
        }
    }

    /// Looks at what is typed outside the chats, and says whether that is
    /// something else than what the window was last saved with.
    pub(in crate::app) fn note_unsent_text(&mut self) -> bool {
        let text = self.unsent_text();
        let changed = text != self.durable.unsent_text;
        self.carried.typed.looked_at = Some(text);
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::alt_tab_test_app;
    use crate::model::{BootId, UnsentCommit};
    use cagents_window_store::SnapshotBase;

    /// A window's store, and what the window saves in it.
    struct Window {
        store: StateStore,
        saved: WorkspaceState,
        directory: tempfile::TempDir,
    }

    impl Window {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("sessions.sqlite3");
            Self {
                store: StateStore::open(database, BootId::new("test")).unwrap(),
                saved: WorkspaceState::default(),
                directory,
            }
        }

        fn save(&mut self, snapshot: &WorkspaceState) {
            let generation = self.saved.generation;
            self.saved = snapshot.clone();
            self.saved.generation = self
                .store
                .save_workspace(
                    &self.saved,
                    SnapshotBase {
                        workspace: generation,
                        cards: &Default::default(),
                    },
                )
                .unwrap()
                .generation;
        }

        /// Another process opens the window, and shows this.
        fn open(&self) -> (State, WorkspaceState) {
            let mut workspace = self.saved.clone();
            let mut carried = State::open(&self.store, workspace.id);
            carried.put_back_typed(&mut workspace);
            (carried, workspace)
        }
    }

    /// What was typed in the window and gave way last.
    fn aside(window: &Window) -> Option<UnsentText> {
        let database = window.directory.path().join("sessions.sqlite3");
        let mut read = CarriedState::read(&database).unwrap();
        let (aside, _) = read.take::<Aside<UnsentText>>(CarriedKey::Window, UNSENT_ASIDE)?;
        Some(aside.text)
    }

    /// The process is killed once what it handed over is on disk.
    fn kill(carried: State) {
        assert!(carried.flush());
        std::mem::forget(carried);
    }

    fn write(workspace: &mut WorkspaceState, checkout: &str, message: &str) {
        let commits = &mut workspace.unsent_text.commits;
        if message.is_empty() {
            commits.remove(Path::new(checkout));
        } else {
            commits.insert(
                checkout.into(),
                UnsentCommit {
                    message: message.into(),
                    amend: false,
                    amends: None,
                    prepared: None,
                },
            );
        }
    }

    fn message(workspace: &WorkspaceState) -> &str {
        (workspace.unsent_text.commits.get(Path::new("/repo")))
            .map_or("", |commit| commit.message.as_str())
    }

    #[test]
    fn text_typed_since_the_last_save_survives_a_kill() {
        let (mut app, _) = alt_tab_test_app();
        let mut window = Window::new();
        window.saved.id = app.durable.id;
        app.carried = window.open().0;
        let typed = |app: &mut Cagents, body: &str| {
            app.dialogs.unsent_pull_requests = vec![crate::model::UnsentPullRequest {
                project: ProjectId::new(),
                worktree: None,
                branch: "topic".into(),
                base: "main".into(),
                head: "topic".into(),
                title: String::new(),
                body: body.into(),
                draft: false,
                candidate: None,
                sent: false,
                unanswered: None,
            }];
            let _ = app.save_unsent_text_soon();
            app.carry_changes();
        };
        typed(&mut app, "Half a");
        typed(&mut app, "Half a sentence");
        kill(std::mem::take(&mut app.carried));
        let (carried, workspace) = window.open();
        let written = &workspace.unsent_text.pull_requests;
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].body, "Half a sentence");

        // Created, which the store hasn't heard of yet.
        app.carried = carried;
        app.dialogs.unsent_pull_requests.clear();
        app.save_unsent_text();
        app.carry_changes();
        kill(std::mem::take(&mut app.carried));
        assert!(window.open().1.unsent_text.is_empty());
    }

    /// `carried` hands over what `workspace` has and is killed; before that,
    /// the window was saved with `saved`.
    fn typed(window: &mut Window, saved: &str, last: &str) {
        let (mut carried, mut workspace) = window.open();
        let before = workspace.clone();
        write(&mut workspace, "/repo", saved);
        carried.carry_snapshot(&workspace.unsent_text, &before);
        let mut snapshot = Arc::new(workspace);
        carried.mark(&mut snapshot);
        window.save(&snapshot);
        let mut workspace = WorkspaceState::clone(&snapshot);
        write(&mut workspace, "/repo", last);
        carried.carry_unsent(&workspace.unsent_text, &snapshot);
        kill(carried);
    }

    /// Another version, one without this file, has the window next.
    fn older(window: &mut Window, message: &str) {
        let mut workspace = window.saved.clone();
        workspace.carried = None;
        workspace.active_worktree = Some(format!("/{}", CardId::new()).into());
        write(&mut workspace, "/repo", message);
        window.save(&workspace);
    }

    #[test]
    fn text_an_older_version_wrote_since_wins() {
        for later in ["newer", ""] {
            let mut window = Window::new();
            typed(&mut window, "old", "old");
            older(&mut window, later);
            for _ in 0..2 {
                let (carried, workspace) = window.open();
                assert_eq!(message(&workspace), later);
                kill(carried);
            }
            // Handed over again as the store has it, it still is the store's.
            let (mut carried, workspace) = window.open();
            carried.carry_unsent(&workspace.unsent_text, &workspace);
            kill(carried);
            older(&mut window, "newest");
            let (carried, workspace) = window.open();
            assert_eq!(message(&workspace), "newest");
            kill(carried);
            assert_eq!(aside(&window), None);
        }
    }

    /// The window is saved, and ended, before the file has what gave way.
    #[test]
    fn text_that_gave_way_is_put_aside_again_until_it_is_on_disk() {
        for room in [true, false] {
            let mut window = Window::new();
            typed(&mut window, "old", "old, and more");
            older(&mut window, "newer");
            let file = window.directory.path().join("carried.sqlite3");
            let file = rusqlite::Connection::open(file).unwrap();
            if !room {
                file.execute_batch(
                    "CREATE TRIGGER full BEFORE UPDATE ON progress
                     BEGIN SELECT RAISE(ABORT, 'disk is full'); END",
                )
                .unwrap();
            }
            let (mut carried, workspace) = window.open();
            assert_eq!(carried.store.is_some(), room);
            match &carried.store {
                Some(store) => store.hold(),
                None => assert_eq!((carried.aside, carried.later.is_some()), (u64::MAX, true)),
            }
            let mut snapshot = Arc::new(workspace);
            carried.mark(&mut snapshot);
            assert_eq!(snapshot.carried, None);
            window.save(&snapshot);
            std::mem::forget(carried);
            if !room {
                file.execute_batch("DROP TRIGGER full").unwrap();
            }
            let (mut carried, workspace) = window.open();
            assert_eq!(message(&workspace), "newer");
            assert!(carried.flush());
            let mut snapshot = Arc::new(workspace);
            carried.mark(&mut snapshot);
            assert!(snapshot.carried.is_some());
            kill(carried);
            let aside = aside(&window).unwrap();
            assert_eq!(aside.commits[Path::new("/repo")].message, "old, and more");
        }
    }

    /// The window is the same as when it was saved last.
    #[test]
    fn a_save_says_that_text_came_and_went() {
        let window = Window::new();
        let (mut carried, mut workspace) = window.open();
        let mut snapshot = Arc::new(workspace.clone());
        carried.mark(&mut snapshot);
        let said = snapshot.carried;
        // Nothing that is saved with the window.
        carried.set(CarriedKey::Window, "reading", Some(&1));
        carried.mark(&mut snapshot);
        assert_eq!(snapshot.carried, said);
        for text in ["sent", ""] {
            write(&mut workspace, "/repo", text);
            carried.carry_unsent(&workspace.unsent_text, &snapshot);
        }
        carried.mark(&mut snapshot);
        assert_eq!(snapshot.carried, Some(carried.store.unwrap().changes()));
    }

    /// Those can reach the disk after the save. Were they counted, a power cut
    /// in between would make what was typed count as missed too.
    #[test]
    fn a_save_does_not_count_how_things_stood_on_screen() {
        let window = Window::new();
        let (mut carried, workspace) = window.open();
        let said = |carried: &mut State| {
            let mut snapshot = Arc::new(workspace.clone());
            carried.mark(&mut snapshot);
            snapshot.carried.unwrap()
        };
        let before = said(&mut carried);
        for &place in PLACES {
            carried.set(CarriedKey::Window, place, Some(&1));
        }
        assert_eq!(said(&mut carried), before);
        carried.set(CarriedKey::Window, UNSENT, Some(&1));
        assert!(said(&mut carried) > before);
    }

    #[test]
    fn text_that_was_never_saved_outlives_an_older_version() {
        // It showed the text as it was saved, and nobody touched it.
        let mut window = Window::new();
        typed(&mut window, "old", "old, and more");
        older(&mut window, "old");
        for _ in 0..2 {
            let (carried, workspace) = window.open();
            assert_eq!(message(&workspace), "old, and more");
            kill(carried);
        }
        // Nor after more was typed that wasn't saved either.
        let (mut carried, mut workspace) = window.open();
        let shown = workspace.clone();
        write(&mut workspace, "/repo", "old, and yet more");
        carried.carry_unsent(&workspace.unsent_text, &shown);
        kill(carried);
        older(&mut window, "old");
        assert_eq!(message(&window.open().1), "old, and yet more");

        // Somebody went on writing there.
        let mut window = Window::new();
        typed(&mut window, "old", "old, and more");
        older(&mut window, "newer");
        for _ in 0..2 {
            let (carried, workspace) = window.open();
            assert_eq!(message(&workspace), "newer");
            kill(carried);
            let aside = aside(&window).unwrap();
            assert_eq!(aside.commits[Path::new("/repo")].message, "old, and more");
        }
    }

    /// What was put back can be sent before the file says anything of that.
    #[test]
    fn text_sent_once_it_was_put_back_stays_away() {
        for later in ["old", "newer"] {
            let mut window = Window::new();
            typed(&mut window, "old", "old, and more");
            older(&mut window, later);
            let (mut carried, mut workspace) = window.open();
            carried.store.as_ref().unwrap().hold();
            let shown = workspace.clone();
            write(&mut workspace, "/repo", "");
            carried.carry_snapshot(&workspace.unsent_text, &shown);
            let mut snapshot = Arc::new(workspace);
            carried.mark(&mut snapshot);
            window.save(&snapshot);
            std::mem::forget(carried);
            for _ in 0..2 {
                let (carried, workspace) = window.open();
                assert_eq!(message(&workspace), "");
                kill(carried);
            }
        }
    }

    #[test]
    fn text_that_gave_way_is_kept_for_a_while_and_not_at_any_length() {
        let window = Window::new();
        let key = CarriedKey::Window;
        let kept = |window: &Window| {
            let (carried, _) = window.open();
            kill(carried);
            aside(window).is_some()
        };
        let mut text = WorkspaceState::default();
        write(&mut text, "/repo", "typed");
        let (mut carried, _) = window.open();
        carried.set_aside(key, UNSENT_ASIDE, &text.unsent_text);
        write(&mut text, "/repo", &"a".repeat(ASIDE_BYTES));
        carried.set_aside(key, UNSENT_ASIDE, &text.unsent_text);
        kill(carried);
        assert!(kept(&window));
        let (carried, _) = window.open();
        let old = Aside {
            draft: true,
            gave_way_at_unix_ms: unix_millis() - crate::model::KeptChatDraft::RETENTION_MS - 1,
            text: UnsentText::default(),
        };
        carried.set(key, UNSENT_ASIDE, Some(&old));
        kill(carried);
        assert!(!kept(&window));
    }
}
