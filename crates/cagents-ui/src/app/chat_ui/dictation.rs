//! Dictating into a chat's composer.
//!
//! The microphone beside the draft, or its shortcut, starts listening; what
//! is said is written into the draft where the caret was, an utterance at a
//! time, while the words still being heard show above the draft. Pressing it
//! again, Escape, or typing stops listening, and the last words follow. Enter
//! stops and sends once they have. A tap of the shortcut toggles; holding it
//! dictates until it is let go.
//!
//! Speech is recognized on this device by `cagents-dictate`, whose model is
//! downloaded the first time, once the reader agrees to it; see
//! [`crate::dictation`].

use std::time::Duration;

use cagents_dictate::{
    catalog::{self, Model},
    protocol::{ErrorKind, Event, InstallEvent, SessionId},
    store,
};
use cosmic::iced::advanced::{self, Widget, layout, renderer, widget::tree};

use super::*;
use crate::dictation::{Client, Level, Update, chosen_model, megabytes};

/// How long the helper keeps its model loaded after dictation, so that the
/// next dictation starts at once. A loaded model holds about 900 MB.
const KEEP_WARM: Duration = Duration::from_secs(120);

/// How long a session told to stop may wait while the helper's recognizer
/// says nothing, for any session, before the helper counts as stuck. Each
/// utterance is at most ten seconds of speech and every result resets the
/// wait, so a working helper is never silent this long; a stuck one does not
/// leave the draft waiting for long.
const STOP_PATIENCE: Duration = Duration::from_secs(10);

/// [`STOP_PATIENCE`] for a session whose model has not loaded yet: loading
/// sends nothing until it is done, and takes longer on a slow disk.
const LOAD_PATIENCE: Duration = Duration::from_secs(30);

/// What a pane says when its dictation ended because the helper got stuck.
const STUCK: &str = "Dictation didn't finish in time, so your last words may be missing.";

/// What is said when dictation failed with a Send or a Create waiting for it.
const NOT_SENT: &str = "Your message wasn't sent.";
const NOT_CREATED: &str = "The pull request wasn't created.";

/// A press of the shortcut held at least this long is push-to-talk: letting
/// it go stops. A shorter one is a tap, which toggles.
const HOLD: Duration = Duration::from_millis(350);

/// Where a dictation session writes its text. A chat's changes when it
/// reconnects or moves to another pane, so a session's is asked for each time
/// (see [`Cagents::dictation_target`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DictationTarget {
    Chat(Target),
    PullRequestBody,
}

#[derive(Default)]
struct PullRequestDictation {
    pane: Option<Pane>,
    progress: Option<(u64, u64)>,
    note: Option<String>,
}

impl PullRequestDictation {
    fn session_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        self.pane.as_mut()?.session_mut(id)
    }

    fn session(&self, id: SessionId) -> Option<&Session> {
        self.pane.as_ref()?.session(id)
    }
}

/// Dictation across the window: one microphone, so one session listens at
/// a time, while another may still be finishing.
pub(in crate::app) struct Shared {
    client: Client,
    /// The session listening now.
    active: Option<SessionId>,
    /// Every session that has not ended, listening or finishing: a session's
    /// last words still reach where it writes after another starts.
    sessions: HashSet<SessionId>,
    /// Dictation state for the open Pull Request description dialog, if any.
    pull_request: PullRequestDictation,
    /// The key that started the session, while it is held.
    held: Option<(keyboard::key::Physical, Instant)>,
    /// Bumped by every session, so a pending idle check knows whether the
    /// helper was used since it was scheduled.
    uses: u64,
    /// Bumped by every result of the helper's recognizer, for any session,
    /// so a session waiting for its last words can tell a busy helper from
    /// a stuck one.
    answers: u64,
    /// Sessions cancelled because their chat closed, which the helper still
    /// holds until it confirms.
    forgotten: HashSet<SessionId>,
    /// The model download under way and how far it has got.
    progress: Option<(&'static str, u64, u64)>,
    /// Why the last download or removal failed, for Settings.
    problem: Option<String>,
    /// The models that problem, or one before it, was with, until each is
    /// downloaded or removed again.
    failed: Vec<&'static str>,
    /// The models downloaded, read when the app starts and after each
    /// download or removal rather than from disk at each view.
    installed: Vec<&'static str>,
}

impl Shared {
    /// Notes how a download or removal of `model` stands: under way or done,
    /// or why it failed.
    pub(super) fn attempted(&mut self, model: &'static str, problem: Option<String>) {
        self.failed.retain(|failed| *failed != model);
        if problem.is_some() {
            self.failed.push(model);
        }
        self.problem = problem;
    }

    /// Whether anything that was said may still become text.
    pub(in crate::app) fn listening(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// The key that started the session, while it is held: its release
    /// ends push-to-talk, whatever has the keyboard then.
    pub(in crate::app) fn held_key(&self) -> Option<keyboard::key::Physical> {
        self.held.map(|(key, _)| key)
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            client: Client::default(),
            active: None,
            sessions: HashSet::new(),
            pull_request: PullRequestDictation::default(),
            held: None,
            uses: 0,
            answers: 0,
            forgotten: HashSet::new(),
            progress: None,
            problem: None,
            failed: Vec::new(),
            installed: installed_models(),
        }
    }
}

/// What dictation shows in one pane's composer.
pub(super) enum Pane {
    /// Asking to download `model` before the first dictation.
    Consent(&'static Model),
    /// The model is downloading.
    Downloading(&'static Model),
    /// The download finished; dictation can start.
    Ready(&'static Model),
    Session(Session),
}

impl Pane {
    pub(super) fn is_session(&self) -> bool {
        matches!(self, Self::Session(_))
    }

    fn session(&self, id: SessionId) -> Option<&Session> {
        match self {
            Self::Session(session) if session.id == id => Some(session),
            _ => None,
        }
    }

    fn session_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        match self {
            Self::Session(session) if session.id == id => Some(session),
            _ => None,
        }
    }

    /// Where a session's text begins and where its next words go, which
    /// follow every change of the draft, an undo step's included.
    pub(super) fn places(&mut self) -> Vec<&mut attachment_draft::Bookmark> {
        match self {
            Self::Session(session) => vec![&mut session.start, &mut session.end],
            _ => Vec::new(),
        }
    }
}

pub(super) struct Session {
    id: SessionId,
    phase: Phase,
    /// The model has loaded; until then speech is kept to transcribe.
    loaded: bool,
    /// The microphone has heard nothing for a while.
    silent: bool,
    /// The words of the utterance still being spoken.
    partial: String,
    /// Where this session's text begins and where the next text goes. Both
    /// follow other edits of the draft, so the text lands where it was
    /// started, and Discard can take back exactly what was dictated.
    start: attachment_draft::Bookmark,
    end: attachment_draft::Bookmark,
    /// Send the draft this way once the last words are in.
    send: Option<PromptMode>,
    /// Create the pull request this describes once the last words are in.
    create: bool,
    level: Level,
    /// Words heard with a capital in the middle of a sentence: names,
    /// which keep it at the start of an utterance too.
    names: HashSet<String>,
}

impl Runtime {
    pub(super) fn has_deferred_dictation_send(&self) -> bool {
        self.dictated_send_mode().is_some()
    }

    /// How the Send waiting for the last words was asked to go, if one is.
    pub(super) fn dictated_send_mode(&self) -> Option<PromptMode> {
        match &self.dictation {
            Some(Pane::Session(session)) => session.send,
            _ => None,
        }
    }

    pub(super) fn cancel_deferred_dictation_send(&mut self) {
        if let Some(Pane::Session(session)) = &mut self.dictation {
            session.send = None;
        }
    }

    /// Gives up a Send that waits for the last words, as the message changed
    /// under it. The words still land in the draft, which stays to be sent
    /// again.
    pub(super) fn withdraw_dictated_send(&mut self) {
        if self.has_deferred_dictation_send() {
            self.cancel_deferred_dictation_send();
            self.renew_standing(
                composer_note::Standing::SendAgain,
                attachment_inserts::SEND_AGAIN,
            );
            let _ = self.present();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The microphone is opening.
    Starting,
    Listening,
    /// Told to stop; the last words are on their way. The microphone is
    /// still open for the first moment of it, to hear them out.
    Finishing,
}

impl Session {
    /// `problem`, and that what waited for the last words didn't go.
    fn failed(&self, problem: &str) -> String {
        let waited = if self.send.is_some() {
            NOT_SENT
        } else if self.create {
            NOT_CREATED
        } else {
            return problem.to_owned();
        };
        let stop = if problem.ends_with(['.', '!', '?']) {
            ""
        } else {
            "."
        };
        format!("{problem}{stop} {waited}")
    }
}

/// What the reader is told when dictation could not go on.
fn problem(kind: ErrorKind, message: &str) -> String {
    match kind {
        ErrorKind::NoInputDevice => "Dictation needs a microphone, and none is connected.".into(),
        ErrorKind::InputUnavailable => {
            format!("The microphone could not be opened: {message}")
        }
        ErrorKind::InputLost => "The microphone was disconnected, so dictation stopped.".into(),
        ErrorKind::ModelMissing | ErrorKind::ModelInvalid => {
            format!("The speech model could not be loaded: {message}")
        }
        ErrorKind::Protocol => format!("Dictation failed: {message}"),
    }
}

// The models downloaded. Looks at a handful of files for each.
fn installed_models() -> Vec<&'static str> {
    let Some(root) = store::root() else {
        return Vec::new();
    };
    catalog::MODELS
        .iter()
        .filter(|model| store::status(&root, model) == store::Status::Installed)
        .map(|model| model.id)
        .collect()
}

/// Writes an utterance's text where `session` is writing inside `content`,
/// keeping the reader's caret where it was if they moved it. Returns the text
/// change and the original caret cursor when text was inserted.
fn insert_dictated_utterance(
    content: &mut text_editor::Content<cosmic::Renderer>,
    session: &mut Session,
    text: &str,
) -> Option<(crate::editor_history::TextChange, text_editor::Cursor)> {
    session.partial.clear();
    if text.is_empty() {
        return None;
    }
    // Names said in the middle of a sentence keep their capital when an
    // utterance starts with one.
    remember_names(&mut session.names, text);
    let mut end = session.end;
    if !end.valid {
        // The place was edited away: the text goes at the end. What lies
        // between isn't all dictated, so Discard no longer takes it back.
        session.start.valid = false;
        end = attachment_draft::Bookmark::new(text_editor::Cursor {
            position: last_position(content),
            selection: None,
        });
    }
    let caret = attachment_draft::Bookmark::capture(content);
    attachment_draft::move_to(content, end.cursor);
    // What the line holds before the words: whether they need a space,
    // and whether they start a sentence.
    let left = content
        .line(end.cursor.position.line)
        .and_then(|line| {
            line.text
                .get(..end.cursor.position.column)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let before = left.chars().next_back();
    let after = content.line(end.cursor.position.line).and_then(|line| {
        line.text
            .get(end.cursor.position.column..)
            .and_then(|right| right.chars().next())
    });
    // The recognizer starts every utterance with a capital, which only
    // belongs where a sentence starts. A name keeps it: a word heard or
    // written with a capital in the middle of a sentence.
    let names = &session.names;
    let text = fit_case(text, &left, |word| {
        names.contains(word)
            || (0..content.line_count())
                .filter_map(|line| content.line(line))
                .any(|line| mid_sentence_capitals(&line.text).any(|name| name == word))
    });
    let mut insertion = String::new();
    if before.is_some_and(|before| !before.is_whitespace()) {
        insertion.push(' ');
    }
    insertion.push_str(&text);
    // A space keeps the words apart from what follows; the next words go
    // before it, after these.
    let spaced = after.is_some_and(|after| !after.is_whitespace());
    if spaced {
        insertion.push(' ');
    }
    let change = attachment_draft::edit(content, text_editor::Edit::Paste(Arc::new(insertion)))?;
    session.start.changed(&change);
    let mut position = change.inserted_end();
    if spaced {
        position.column -= 1;
    }
    session.end = attachment_draft::Bookmark::new(text_editor::Cursor {
        position,
        selection: None,
    });
    // A caret elsewhere stays there; one at the insertion point follows
    // the text, as typing would.
    if caret.valid
        && caret.cursor != end.cursor
        && let Some(mapped) = attachment_draft::mapped(caret.cursor, &change)
    {
        attachment_draft::move_to(content, mapped);
    }
    Some((change, caret.cursor))
}

fn dictation_control_button<'a>(
    pane: Option<&Pane>,
    shortcuts: &crate::settings::KeyboardShortcuts,
    id: widget::Id,
    on_press: Option<Message>,
) -> Option<Element<'a, Message>> {
    use crate::workspace_widget::{GlobalShortcut, shortcut_tooltip_named};
    if !crate::dictation::available() {
        return None;
    }
    let (tooltip, selected) = match pane {
        Some(Pane::Session(session)) if session.phase == Phase::Finishing => (
            crate::interaction::RichTip::new("Finishing dictation"),
            true,
        ),
        Some(Pane::Session(_)) => (
            shortcut_tooltip_named(GlobalShortcut::Dictate, shortcuts, "Stop dictating"),
            true,
        ),
        _ => (
            shortcut_tooltip_named(GlobalShortcut::Dictate, shortcuts, "Dictate"),
            false,
        ),
    };
    Some(
        crate::ui_controls::icon_button(Icon::Microphone, tooltip)
            .id(id)
            .selected(selected)
            .tone(crate::design::Tone::Themed(if selected {
                design::accent_color
            } else {
                design::muted_icon_color
            }))
            .on_press_maybe(on_press)
            .into(),
    )
}

fn dictation_strip<'a>(
    children: Vec<Element<'a, Message>>,
    radii: [f32; 4],
    bordered: bool,
) -> Element<'a, Message> {
    widget::container(
        widget::row::with_children(children)
            .spacing(step::GAP_S)
            .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding(step::GAP_S)
    .class(design::surface(Some(design::sunken), radii, bordered))
    .into()
}

fn dictation_caption<'a>(
    text: String,
    class: fn(&cosmic::Theme) -> iced::widget::text::Style,
) -> Element<'a, Message> {
    design::caption(text)
        .class(cosmic::theme::Text::Custom(class))
        .wrapping(iced::widget::text::Wrapping::Word)
        .width(Length::Fill)
        .into()
}

struct DictationViewSpec {
    consent_suffix: &'static str,
    download_id: widget::Id,
    dismiss: Message,
    download: Message,
    ready_dismiss: Element<'static, Message>,
    dictate: Message,
    discard: Message,
    stop: Message,
    radii: [f32; 4],
    bordered: bool,
}

fn dictation_pane_view<'a>(
    pane: &Pane,
    progress: Option<(u64, u64)>,
    spec: DictationViewSpec,
) -> Element<'a, Message> {
    let strip = |children| dictation_strip(children, spec.radii, spec.bordered);
    match pane {
        Pane::Consent(model) => strip(vec![
            crate::ui_controls::passive_icon(Icon::Microphone, design::COMPACT_ICON_SIZE),
            dictation_caption(
                format!(
                    "Dictation recognizes speech on this computer with {}, a {} MB \
                     download. {}",
                    model.name,
                    megabytes(model.size()),
                    spec.consent_suffix,
                ),
                design::secondary_text,
            ),
            crate::ui_controls::button::quiet("Not now")
                .on_press(spec.dismiss)
                .into(),
            crate::ui_controls::button::primary("Download")
                .id(spec.download_id)
                .on_press(spec.download)
                .into(),
        ]),
        Pane::Downloading(model) => {
            let text = match progress {
                Some((done, total)) if total > 0 => format!(
                    "Downloading {}: {} of {} MB",
                    model.name,
                    megabytes(done),
                    megabytes(total)
                ),
                _ => format!("Downloading {}…", model.name),
            };
            strip(vec![
                crate::ui_controls::activity_spinner(
                    f32::from(design::COMPACT_ICON_SIZE),
                    design::muted_icon_color,
                ),
                dictation_caption(text, design::secondary_text),
                crate::ui_controls::button::quiet("Cancel")
                    .on_press(action(Action::DictationCancelDownload))
                    .into(),
            ])
        }
        Pane::Ready(model) => strip(vec![
            crate::ui_controls::passive_icon(Icon::Microphone, design::COMPACT_ICON_SIZE),
            dictation_caption(
                format!("{} is ready. Start dictating when you are.", model.name),
                design::secondary_text,
            ),
            spec.ready_dismiss,
            crate::ui_controls::button::primary("Dictate")
                .on_press(spec.dictate)
                .into(),
        ]),
        Pane::Session(session) => {
            let heard = if !session.partial.is_empty() {
                dictation_caption(session.partial.clone(), design::muted_text)
            } else {
                dictation_caption(
                    match session.phase {
                        Phase::Starting => "Opening the microphone…",
                        Phase::Finishing if session.create => {
                            "Finishing. The pull request is created once your last words are in."
                        }
                        Phase::Finishing => "Finishing…",
                        Phase::Listening if session.silent => {
                            "Listening, but the microphone hears nothing. Check that it \
                             is not muted."
                        }
                        Phase::Listening if !session.loaded => {
                            "Listening. The speech model is loading; keep talking."
                        }
                        Phase::Listening => "Listening…",
                    }
                    .to_owned(),
                    if session.silent {
                        design::warning_text
                    } else {
                        design::secondary_text
                    },
                )
            };
            let indicator: Element<'_, Message> = if session.phase == Phase::Finishing {
                crate::ui_controls::activity_spinner(
                    f32::from(design::COMPACT_ICON_SIZE),
                    design::muted_icon_color,
                )
            } else {
                meter(session.level.clone())
            };
            let finishing = session.phase == Phase::Finishing;
            strip(vec![
                indicator,
                heard,
                crate::ui_controls::button::quiet("Discard")
                    .on_press(spec.discard)
                    .into(),
                crate::ui_controls::button::secondary("Done")
                    .on_press_maybe((!finishing).then_some(spec.stop))
                    .into(),
            ])
        }
    }
}

impl Runtime {
    /// Whether this pane is listening, as opposed to finishing or idle.
    #[cfg(test)]
    pub(super) fn dictating(&self) -> bool {
        matches!(
            &self.dictation,
            Some(Pane::Session(session)) if session.phase != Phase::Finishing
        )
    }

    fn dictation_session(&self, id: SessionId) -> Option<&Session> {
        self.dictation.as_ref()?.session(id)
    }

    fn session_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        self.dictation.as_mut()?.session_mut(id)
    }

    /// Writes an utterance's text where this session's text goes, keeping
    /// the reader's caret where it was if they moved it.
    fn dictation_insert(&mut self, id: SessionId, text: &str) {
        let Some(Pane::Session(session)) = &mut self.dictation else {
            return;
        };
        if session.id != id {
            return;
        }
        let Some((change, caret_before)) =
            insert_dictated_utterance(&mut self.composer, session, text)
        else {
            return;
        };
        self.follow_draft_change(draft_input::Mutation::Text(&change));
        self.refresh_reference_counts();
        // Each utterance is a step of its own: undo takes it back out and
        // returns the caret to where the reader had it.
        self.composer_undo.record(
            change,
            crate::editor_history::EditKind::Other,
            caret_before,
            self.composer.cursor(),
            std::time::Instant::now(),
        );
        self.revision = self.revision.wrapping_add(1);
        self.dismiss_suggestion();
        self.completion.restart(true);
        self.adopt_recalled_prompt();
    }

    /// Follows an edit of the draft other than dictation's own.
    pub(super) fn dictation_edited(&mut self, change: &crate::editor_history::TextChange) {
        if let Some(Pane::Session(session)) = &mut self.dictation {
            session.start.changed(change);
            session.end.changed(change);
        }
    }

    /// Follows a paste or a picture that landed in the draft. It wasn't
    /// dictated, so Discard must not take it: one that lands where dictation
    /// starts stays ahead of the words, and one that lands among them leaves
    /// Discard nothing it can take back whole.
    pub(super) fn dictation_joined(&mut self, change: &crate::editor_history::TextChange) {
        let Some(Pane::Session(session)) = &mut self.dictation else {
            return;
        };
        let at = |position: text_editor::Position| (position.line, position.column);
        let (start, end) = (session.start.cursor.position, session.end.cursor.position);
        if change.removed.is_empty() && at(change.start) == at(start) {
            let after = attachment_draft::Bookmark::new(text_editor::Cursor {
                position: change.inserted_end(),
                selection: None,
            });
            if at(start) == at(end) && session.end.valid {
                session.end = after;
            } else {
                session.end.changed(change);
            }
            if session.start.valid {
                session.start = after;
            }
            return;
        }
        let among = at(start) <= at(change.start) && at(change.start) < at(end);
        session.start.changed(change);
        session.end.changed(change);
        if among {
            session.start.valid = false;
        }
    }

    /// A name was picked for the draft, which doesn't stop dictation as typing
    /// does. What follows goes at the end, after the name, and Discard keeps
    /// what is there, as the name can lie among the dictated words.
    pub(super) fn dictation_lost_place(&mut self) {
        if let Some(Pane::Session(session)) = &mut self.dictation {
            session.start.valid = false;
            session.end.valid = false;
        }
    }

    /// The whole draft was replaced, as sending it does: what is said next
    /// goes at the end of the new one.
    pub(super) fn dictation_draft_replaced(&mut self) {
        let end = attachment_draft::Bookmark::new(text_editor::Cursor {
            position: last_position(&self.composer),
            selection: None,
        });
        if let Some(Pane::Session(session)) = &mut self.dictation {
            session.start = end;
            session.end = end;
        }
    }

    /// Takes back the text this session wrote, if it is still as written.
    fn dictation_take_back(&mut self) {
        let Some(Pane::Session(session)) = &self.dictation else {
            return;
        };
        let (start, end) = (session.start, session.end);
        if !start.valid || !end.valid || start.cursor.position == end.cursor.position {
            return;
        }
        let before = self.composer.selection_span();
        let inline = self.inline_references();
        attachment_draft::move_to(
            &mut self.composer,
            text_editor::Cursor {
                position: end.cursor.position,
                selection: Some(start.cursor.position),
            },
        );
        if let Some(change) = attachment_draft::edit(&mut self.composer, text_editor::Edit::Delete)
        {
            self.follow_draft_change(draft_input::Mutation::Text(&change));
            // Discarding is a step too, so undo brings the words back.
            self.composer_undo.record(
                change,
                crate::editor_history::EditKind::Other,
                before,
                self.composer.cursor(),
                std::time::Instant::now(),
            );
        }
        self.reconcile_references(inline, TrayPlace::BesideReferences);
        self.revision = self.revision.wrapping_add(1);
        self.completion.restart(true);
    }

    /// The microphone control beside the draft, when this copy of cagents
    /// can dictate.
    pub(super) fn dictation_control(
        &self,
        shortcuts: &crate::settings::KeyboardShortcuts,
        enabled: bool,
    ) -> Option<Element<'_, Message>> {
        let target = self.target;
        dictation_control_button(
            self.dictation.as_ref(),
            shortcuts,
            card_control_id(target.card, "chat-dictate"),
            enabled.then(|| action(Action::Dictate(target))),
        )
    }

    /// What dictation shows above the draft: the words being heard while
    /// listening, or the question and progress of the first download.
    pub(super) fn dictation_view(&self) -> Option<Element<'_, Message>> {
        let target = self.target;
        let pane = self.dictation.as_ref()?;
        Some(dictation_pane_view(
            pane,
            self.dictation_progress,
            DictationViewSpec {
                consent_suffix: "Your voice is not sent anywhere; the text is sent like anything you type.",
                download_id: card_control_id(target.card, "chat-dictation-download"),
                dismiss: action(Action::DictationDismiss(target)),
                download: action(Action::DictationDownload(target)),
                ready_dismiss: small_icon(Icon::Close, "Dismiss", Action::DictationDismiss(target)),
                dictate: action(Action::Dictate(target)),
                discard: action(Action::DictationDiscard(target)),
                stop: action(Action::DictationStop(target)),
                radii: [design::RADIUS_M, design::RADIUS_M, 0.0, 0.0],
                bordered: false,
            },
        ))
    }
}

/// `line` without the indentation and Markdown marker that begin it: a
/// bullet, a task box, a number, a heading or a quote.
fn content(line: &str) -> &str {
    let line = line.trim_start();
    let Some((marker, rest)) = line.split_once(char::is_whitespace) else {
        return if is_marker(line) { "" } else { line };
    };
    if !is_marker(marker) {
        return line;
    }
    let rest = rest.trim_start();
    // A task box after its bullet.
    ["[ ]", "[x]", "[X]"]
        .iter()
        .find_map(|task| rest.strip_prefix(task))
        .unwrap_or(rest)
        .trim_start()
}

/// Whether `word` begins a Markdown block rather than its text.
fn is_marker(word: &str) -> bool {
    matches!(word, "-" | "*" | "+" | ">")
        || (word.len() <= 6 && !word.is_empty() && word.chars().all(|c| c == '#'))
        || word
            .strip_suffix(['.', ')'])
            .is_some_and(|number| !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
}

/// Whether text after `left` starts a sentence: nothing but a line's
/// indentation or Markdown marker before it, or the end of a sentence or a
/// colon, perhaps followed by a closing quote or bracket.
fn starts_sentence(left: &str) -> bool {
    let left = without_closing_punctuation(content(left).trim_end());
    left.is_empty() || ends_sentence(left)
}

/// Abbreviations whose period does not end a sentence.
const ABBREVIATIONS: [&str; 8] = ["Mr.", "Mrs.", "Ms.", "Dr.", "St.", "e.g.", "i.e.", "vs."];

fn without_closing_punctuation(text: &str) -> &str {
    text.trim_end_matches([
        '"', '\'', ')', ']', '}', '\u{201d}', '\u{2019}', '\u{bb}', '*', '_',
    ])
}

fn ends_sentence(text: &str) -> bool {
    if !text.ends_with('.') {
        return text.ends_with(['!', '?', ':', '\u{2026}']);
    }
    let word = text
        .split_whitespace()
        .next_back()
        .unwrap_or_default()
        .trim_start_matches(|c: char| !c.is_alphanumeric());
    !ABBREVIATIONS
        .iter()
        .any(|abbreviation| word.eq_ignore_ascii_case(abbreviation))
}

/// A word without the punctuation around it or a possessive "'s".
fn bare(word: &str) -> &str {
    let word = word
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '\u{2019}')
        .trim_start_matches(['\'', '\u{2019}']);
    word.strip_suffix("'s")
        .or_else(|| word.strip_suffix("\u{2019}s"))
        .unwrap_or(word)
        .trim_end_matches(['\'', '\u{2019}'])
}

/// "I" and its contractions, which are written with a capital anywhere.
fn is_i(word: &str) -> bool {
    word == "I"
        || ["I'", "I\u{2019}"]
            .iter()
            .any(|prefix| word.starts_with(prefix))
}

/// The words `text` capitalizes in the middle of a sentence, "I" aside.
/// Each line starts afresh, after its Markdown marker.
fn mid_sentence_capitals(text: &str) -> impl Iterator<Item = &str> {
    text.lines().flat_map(|line| {
        let mut sentence_start = true;
        content(line).split_whitespace().filter_map(move |word| {
            let sentence_word = without_closing_punctuation(word);
            // Inline markers and detached closing quotes leave the boundary
            // set by the surrounding prose.
            if sentence_word.is_empty() || is_marker(word) {
                return None;
            }
            let ends = ends_sentence(sentence_word);
            let starts = std::mem::replace(&mut sentence_start, ends);
            let core = bare(word);
            (!starts && !is_i(core) && core.chars().next().is_some_and(char::is_uppercase))
                .then_some(core)
        })
    })
}

/// Adds to `names` the words `text` capitalizes in the middle of a sentence.
fn remember_names(names: &mut HashSet<String>, text: &str) {
    names.extend(mid_sentence_capitals(text).map(str::to_owned));
}

/// `text`, an utterance as recognized, as it reads after `left`, what its
/// line holds before it: its first letter lowercased unless a sentence
/// starts there. "I", words with capitals past their first letter, such as
/// "API" or "GitHub", and names keep theirs.
fn fit_case<'a>(text: &'a str, left: &str, is_name: impl FnOnce(&str) -> bool) -> Cow<'a, str> {
    if starts_sentence(left) {
        return Cow::Borrowed(text);
    }
    let Some(first) = text.split_whitespace().next() else {
        return Cow::Borrowed(text);
    };
    let core = bare(first);
    let mut letters = core.chars();
    if !letters.next().is_some_and(char::is_uppercase)
        || letters.any(char::is_uppercase)
        || is_i(core)
        || is_name(core)
    {
        return Cow::Borrowed(text);
    }
    // The capital is the first letter: only spaces and punctuation, such
    // as an opening quote, come before it.
    let Some((offset, capital)) = text.char_indices().find(|(_, c)| c.is_alphanumeric()) else {
        return Cow::Borrowed(text);
    };
    let mut cased = String::with_capacity(text.len());
    cased.push_str(&text[..offset]);
    cased.extend(capital.to_lowercase());
    cased.push_str(&text[offset + capital.len_utf8()..]);
    Cow::Owned(cased)
}

/// Gives the keyboard to `target`'s message box.
pub(super) fn focus_composer(target: Target) -> Task<Message> {
    focus(target, "chat-composer")
}

/// The end of the draft.
fn last_position(content: &text_editor::Content<cosmic::Renderer>) -> text_editor::Position {
    let line = content.line_count().saturating_sub(1);
    let column = content.line(line).map_or(0, |line| line.text.len());
    text_editor::Position { line, column }
}

impl Cagents {
    fn dictation_target_present(&self, target: DictationTarget) -> bool {
        match target {
            DictationTarget::Chat(target) => self.chat_runtime(target).is_some(),
            DictationTarget::PullRequestBody => self.dialogs.pull_request.is_some(),
        }
    }

    fn dictation_pane_mut(&mut self, target: DictationTarget) -> Option<&mut Option<Pane>> {
        match target {
            DictationTarget::Chat(target) => self
                .chat_runtime_mut(target)
                .map(|runtime| &mut runtime.dictation),
            DictationTarget::PullRequestBody => self
                .dialogs
                .pull_request
                .is_some()
                .then_some(&mut self.chat_ui.dictation.pull_request.pane),
        }
    }

    /// Where session `id` writes now: whatever holds it, however it has been
    /// addressed since. `None` once that has closed.
    fn dictation_target(&self, id: SessionId) -> Option<DictationTarget> {
        if self.dialogs.pull_request.is_some()
            && self.chat_ui.dictation.pull_request.session(id).is_some()
        {
            return Some(DictationTarget::PullRequestBody);
        }
        self.cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => Some(runtime),
                _ => None,
            })
            .chain(self.chat_ui.parked.values())
            .find(|runtime| runtime.dictation_session(id).is_some())
            .map(|runtime| DictationTarget::Chat(runtime.target))
    }

    fn dictation_session_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        match self.dictation_target(id)? {
            DictationTarget::Chat(target) => self.chat_runtime_mut(target)?.session_mut(id),
            DictationTarget::PullRequestBody => self.chat_ui.dictation.pull_request.session_mut(id),
        }
    }

    fn dictation_set_progress(&mut self, target: DictationTarget, progress: Option<(u64, u64)>) {
        match target {
            DictationTarget::Chat(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.dictation_progress = progress;
                }
            }
            DictationTarget::PullRequestBody => {
                self.chat_ui.dictation.pull_request.progress = progress;
            }
        }
    }

    fn dictation_note(&mut self, target: DictationTarget, note: Option<String>) {
        match target {
            DictationTarget::Chat(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    match note {
                        Some(message) => runtime.note_attempt(message),
                        None => runtime.drop_attempt_note(),
                    }
                }
            }
            DictationTarget::PullRequestBody => {
                self.chat_ui.dictation.pull_request.note = note;
            }
        }
    }

    fn dictation_capture_start(
        &self,
        target: DictationTarget,
    ) -> Option<attachment_draft::Bookmark> {
        let editor = match target {
            DictationTarget::Chat(target) => &*self.chat_runtime(target)?.composer,
            DictationTarget::PullRequestBody => &self.dialogs.pull_request.as_ref()?.body.0,
        };
        let here = attachment_draft::Bookmark::capture(editor);
        Some(if here.valid {
            attachment_draft::Bookmark::new(text_editor::Cursor {
                position: here.cursor.position,
                selection: None,
            })
        } else {
            here
        })
    }

    fn dictation_focus_composer(target: DictationTarget) -> Task<Message> {
        match target {
            DictationTarget::Chat(target) => focus_composer(target),
            DictationTarget::PullRequestBody => Task::none(),
        }
    }

    fn dictation_focus_download(target: DictationTarget) -> Task<Message> {
        match target {
            DictationTarget::Chat(target) => focus(target, "chat-dictation-download"),
            DictationTarget::PullRequestBody => Task::none(),
        }
    }

    fn dictation_default_send(&self, target: DictationTarget) -> Option<PromptMode> {
        match target {
            DictationTarget::Chat(target) if self.settings.dictation_sends => self
                .chat_runtime(target)
                .map(|runtime| runtime.submit_modes()[0]),
            _ => None,
        }
    }

    /// Starts dictating into `target`, or stops if it is already dictating.
    /// `held` is the key that pressed the shortcut.
    fn dictation_toggle_target(
        &mut self,
        target: DictationTarget,
        held: Option<keyboard::key::Physical>,
    ) -> Task<Message> {
        let model = chosen_model(
            self.settings
                .dictation_model
                .as_deref()
                .unwrap_or(catalog::DEFAULT),
        );
        let installing = self.chat_ui.dictation.client.installing();
        let progress = self
            .chat_ui
            .dictation
            .progress
            .map(|(_, done, total)| (done, total));
        // A model the app has not seen arrive may have been downloaded by
        // another copy of cagents or from the command line; look again
        // before asking to download it.
        if !self.chat_ui.dictation.installed.contains(&model.id) {
            self.chat_ui.dictation.installed = installed_models();
        }
        let installed = self.chat_ui.dictation.installed.contains(&model.id);
        let send = self.dictation_default_send(target);
        let Some(pane) = self.dictation_pane_mut(target) else {
            return Task::none();
        };
        match pane {
            Some(Pane::Session(session)) => {
                if session.phase != Phase::Finishing {
                    let id = session.id;
                    self.dictation_stop(id, send);
                    return Self::dictation_focus_composer(target);
                }
                return Task::none();
            }
            Some(Pane::Consent(_)) => {
                *pane = None;
                return Task::none();
            }
            Some(Pane::Downloading(_)) => return Task::none(),
            Some(Pane::Ready(_)) | None => {}
        }
        if installing == Some(model.id) {
            *pane = Some(Pane::Downloading(model));
            self.dictation_set_progress(target, progress);
            return Task::none();
        }
        if !installed {
            *pane = Some(Pane::Consent(model));
            if target == DictationTarget::PullRequestBody {
                self.dictation_note(target, None);
            }
            return Self::dictation_focus_download(target);
        }
        // One microphone: dictation elsewhere stops, keeping its words,
        // which still reach it by its session.
        self.stop_active_dictation_for_switch();
        let started = self.chat_ui.dictation.client.start(model.id);
        let level = self.chat_ui.dictation.client.level();
        let Some(here) = self.dictation_capture_start(target) else {
            return Task::none();
        };
        match started {
            Ok(id) => {
                // Listening again answers a dictation that failed before.
                self.dictation_note(target, None);
                if let Some(pane) = self.dictation_pane_mut(target) {
                    *pane = Some(Pane::Session(Session {
                        id,
                        phase: Phase::Starting,
                        loaded: false,
                        silent: false,
                        partial: String::new(),
                        start: here,
                        end: here,
                        send: None,
                        create: false,
                        level,
                        names: HashSet::new(),
                    }));
                }
                self.chat_ui.dictation.active = Some(id);
                self.chat_ui.dictation.sessions.insert(id);
                self.chat_ui.dictation.uses += 1;
                self.chat_ui.dictation.held = held.map(|key| (key, Instant::now()));
            }
            Err(message) => {
                if let Some(pane) = self.dictation_pane_mut(target) {
                    *pane = None;
                }
                self.dictation_note(target, Some(message));
            }
        }
        Self::dictation_focus_composer(target)
    }

    /// The microphone or its shortcut: starts dictating in `target`, or
    /// stops if it is dictating. `held` is the key that pressed it.
    pub(super) fn dictation_toggle(
        &mut self,
        target: Target,
        held: Option<keyboard::key::Physical>,
    ) -> Task<Message> {
        self.dictation_toggle_target(DictationTarget::Chat(target), held)
    }

    fn stop_active_dictation_for_switch(&mut self) {
        if let Some(id) = self.chat_ui.dictation.active.take() {
            if let Some(session) = self.dictation_session_mut(id) {
                session.phase = Phase::Finishing;
            }
            self.chat_ui.dictation.client.stop(id);
        }
    }

    /// Toggles voice dictation into the Pull Request description editor.
    pub(in crate::app) fn pull_request_dictation_toggle(
        &mut self,
        held: Option<keyboard::key::Physical>,
    ) -> Task<Message> {
        // Dictation under way here still stops where the helper has gone.
        let under_way = matches!(
            self.chat_ui.dictation.pull_request.pane,
            Some(Pane::Session(_))
        );
        if !under_way && !crate::dictation::available() {
            return Task::none();
        }
        self.dictation_toggle_target(DictationTarget::PullRequestBody, held)
    }

    pub(in crate::app) fn pull_request_dictation_stop_active(&mut self) -> Task<Message> {
        let Some(Pane::Session(session)) = &self.chat_ui.dictation.pull_request.pane else {
            return Task::none();
        };
        if session.phase == Phase::Finishing {
            return Task::none();
        }
        let id = session.id;
        self.dictation_stop(id, None);
        Task::none()
    }

    pub(in crate::app) fn pull_request_dictation_discard(&mut self) -> Task<Message> {
        self.dictation_discard_target(DictationTarget::PullRequestBody)
    }

    pub(in crate::app) fn pull_request_dictation_download(&mut self) -> Task<Message> {
        self.dictation_download_target(DictationTarget::PullRequestBody)
    }

    pub(in crate::app) fn pull_request_dictation_dismiss(&mut self) {
        if !self.pull_request_dictating() {
            self.chat_ui.dictation.pull_request.pane = None;
        }
        self.chat_ui.dictation.pull_request.note = None;
    }

    pub(in crate::app) fn pull_request_dictation_edited(&mut self) {
        if let Some(Pane::Session(session)) = &mut self.chat_ui.dictation.pull_request.pane {
            session.start.valid = false;
            session.end.valid = false;
        }
    }

    pub(in crate::app) fn pull_request_dictation_forget(&mut self) {
        let dictated = std::mem::take(&mut self.chat_ui.dictation.pull_request);
        if let Some(Pane::Session(session)) = dictated.pane {
            self.dictation_cancel(session.id);
        }
    }

    /// Cancels session `id`, whose words have nowhere to go: the microphone
    /// closes now, and the session ends when the helper confirms.
    fn dictation_cancel(&mut self, id: SessionId) {
        let shared = &mut self.chat_ui.dictation;
        if shared.sessions.contains(&id) && shared.forgotten.insert(id) {
            shared.client.cancel(id);
        }
        if shared.active == Some(id) {
            shared.active = None;
            shared.held = None;
        }
    }

    fn pull_request_dictation_insert(&mut self, id: SessionId, text: &str) -> Task<Message> {
        let Some(dialog) = &mut self.dialogs.pull_request else {
            return Task::none();
        };
        let Some(session) = self.chat_ui.dictation.pull_request.session_mut(id) else {
            return Task::none();
        };
        let _ = insert_dictated_utterance(&mut dialog.body.0, session, text);
        self.save_open_pull_request()
    }

    /// Whether something is being dictated into the open dialog, its last
    /// words included.
    pub(in crate::app) fn pull_request_dictating(&self) -> bool {
        self.chat_ui
            .dictation
            .pull_request
            .pane
            .as_ref()
            .is_some_and(Pane::is_session)
    }

    /// Create was pressed: while the description is being dictated it stops
    /// listening, and the pull request is created once the last words are
    /// in. Whether it waits for them.
    pub(in crate::app) fn pull_request_waits_for_dictation(&mut self) -> bool {
        let dictated = &mut self.chat_ui.dictation.pull_request;
        let Some(Pane::Session(session)) = &mut dictated.pane else {
            return false;
        };
        session.create = true;
        dictated.note = None;
        drop(self.pull_request_dictation_stop_active());
        true
    }

    /// Gives up a Create that waits for the last words, as the pull request
    /// changed under it.
    pub(in crate::app) fn withdraw_dictated_pull_request(&mut self) {
        let dictated = &mut self.chat_ui.dictation.pull_request;
        if let Some(Pane::Session(session)) = &mut dictated.pane
            && std::mem::take(&mut session.create)
        {
            dictated.note = Some(
                "You changed the pull request before it was created. Create it again when it is ready."
                    .to_owned(),
            );
        }
    }

    /// The dialog is closing while it is dictated into: the words being heard
    /// are kept as they show, with the rest of what was written.
    pub(in crate::app) fn pull_request_dictation_keep_heard(&mut self) -> Task<Message> {
        let Some(Pane::Session(session)) = &mut self.chat_ui.dictation.pull_request.pane else {
            return Task::none();
        };
        let heard = std::mem::take(&mut session.partial);
        if heard.is_empty() {
            return Task::none();
        }
        let id = session.id;
        self.pull_request_dictation_insert(id, &heard)
    }

    pub(in crate::app) fn pull_request_dictation_control(&self) -> Option<Element<'_, Message>> {
        dictation_control_button(
            self.chat_ui.dictation.pull_request.pane.as_ref(),
            &self.settings.keyboard_shortcuts,
            widget::Id::new("dialog.pull-request.dictate"),
            Some(Message::PullRequestDictate),
        )
    }

    pub(in crate::app) fn pull_request_dictation_view(&self) -> Option<Element<'_, Message>> {
        let pr = &self.chat_ui.dictation.pull_request;
        if let Some(pane) = pr.pane.as_ref() {
            return Some(dictation_pane_view(
                pane,
                pr.progress,
                DictationViewSpec {
                    consent_suffix: "Your voice is not sent anywhere.",
                    download_id: widget::Id::new("dialog.pull-request.dictation-download"),
                    dismiss: Message::PullRequestDictationDismiss,
                    download: Message::PullRequestDictationDownload,
                    ready_dismiss: crate::ui_controls::button::quiet("Dismiss")
                        .on_press(Message::PullRequestDictationDismiss)
                        .into(),
                    dictate: Message::PullRequestDictate,
                    discard: Message::PullRequestDictationDiscard,
                    stop: Message::PullRequestDictationStop,
                    radii: [design::RADIUS_S; 4],
                    bordered: true,
                },
            ));
        }
        pr.note.as_ref().map(|note| {
            dictation_strip(
                vec![
                    dictation_caption(note.clone(), design::warning_text),
                    crate::ui_controls::button::quiet("Dismiss")
                        .on_press(Message::PullRequestDictationDismiss)
                        .into(),
                ],
                [design::RADIUS_S; 4],
                true,
            )
        })
    }

    /// The shortcut or the palette: dictation in the focused chat. `held` is
    /// the key pressed, so that holding it is push-to-talk.
    pub(in crate::app) fn dictate_focused(
        &mut self,
        held: Option<keyboard::key::Physical>,
    ) -> Task<Message> {
        let Some(card) = self.composing_card() else {
            return Task::none();
        };
        if !crate::dictation::available() || self.pane_content_inputs_blocked(card) {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        // The microphone is disabled on these terms; its shortcut says why.
        // Dictation already under way here still stops from it, keeping its
        // words.
        let under_way = matches!(
            runtime.dictation,
            Some(Pane::Session(_) | Pane::Consent(_) | Pane::Downloading(_))
        );
        let starting = self.chat_start_pending(card)
            && !self.chat_opens_to_page(card)
            && !self.start_keeps_draft(card);
        if !under_way && (starting || self.chat_composer_read_only(card)) {
            self.say_in_chat(
                card,
                "This message box takes no typing now, so dictation can't start.",
            );
            return Task::none();
        }
        let target = runtime.target;
        self.dictation_toggle(target, held)
    }

    /// Stops session `id` listening; `send` sends a chat's draft that way once
    /// the last words are in. The keyboard stays where it is: only a caller
    /// whose gesture was made where it writes may move it there.
    pub(super) fn dictation_stop(&mut self, id: SessionId, send: Option<PromptMode>) {
        let Some(session) = self.dictation_session_mut(id) else {
            return;
        };
        session.phase = Phase::Finishing;
        session.send = send.or(session.send);
        if self.chat_ui.dictation.active == Some(id) {
            self.chat_ui.dictation.active = None;
        }
        self.chat_ui.dictation.held = None;
        self.chat_ui.dictation.client.stop(id);
    }

    /// Stop pressed for `target`: in its strip, on its tab, or in the banner
    /// shown while it is out of sight. The keyboard goes to a message box
    /// only where the reader can see it.
    pub(super) fn dictation_stop_pressed(&mut self, target: Target) -> Task<Message> {
        let Some(id) = self.dictation_listening(target) else {
            return Task::none();
        };
        // Read first: a stopped microphone is no longer out of sight.
        let seen = self.dictation_out_of_sight() != Some(target);
        self.dictation_stop(id, None);
        if seen {
            focus_composer(target)
        } else {
            Task::none()
        }
    }

    /// Whether a session waits for the helper to end it: one told to stop,
    /// one whose chat closed, or one whose pane is gone. `Some(loaded)`
    /// while one does, `loaded` being whether every such session's model
    /// has loaded. Waiting sessions share one watch on the helper's
    /// silence: one that joins inherits the silence so far, as the helper
    /// serves them in turn and is stuck for all of them alike.
    fn dictation_waiting(&self) -> Option<bool> {
        let shared = &self.chat_ui.dictation;
        shared.sessions.iter().fold(None, |waiting, &id| {
            let session = self.dictation_session(id);
            let waits = shared.forgotten.contains(&id)
                || session.is_none_or(|session| session.phase == Phase::Finishing);
            if !waits {
                return waiting;
            }
            let loaded = session.is_none_or(|session| session.loaded);
            Some(waiting.unwrap_or(true) && loaded)
        })
    }

    fn dictation_session(&self, id: SessionId) -> Option<&Session> {
        match self.dictation_target(id)? {
            DictationTarget::Chat(target) => self.chat_runtime(target)?.dictation_session(id),
            DictationTarget::PullRequestBody => self.chat_ui.dictation.pull_request.session(id),
        }
    }

    /// The helper's recognizer has said nothing since its `answers`th result
    /// while a session waited for it. A helper still at work, on that
    /// session or one ahead of it, has moved on since; one that has been
    /// silent all along is stuck, so it is stopped and every session it held
    /// ends, keeping what was written and saying the rest may be missing. A
    /// send that was waiting does not go: the draft may be cut short.
    pub(super) fn dictation_overdue(&mut self, answers: u64) {
        if self.chat_ui.dictation.answers != answers || self.dictation_waiting().is_none() {
            return;
        }
        self.chat_ui.dictation.client.abandon();
        self.dictation_lost(STUCK);
    }

    /// Sending `target`'s draft while it dictates: it stops listening if it
    /// still is, and sends once the last words are in. `None` when it is not
    /// dictating, and the draft goes now.
    ///
    /// A draft that can't go now says why at once, rather than only once
    /// the last words are in; they still land in the draft, which is kept,
    /// and the send is tried then, saying again why if it still can't go.
    pub(super) fn dictation_send(
        &mut self,
        target: Target,
        mode: PromptMode,
    ) -> Option<Task<Message>> {
        if !self
            .chat_runtime(target)?
            .dictation
            .as_ref()
            .is_some_and(Pane::is_session)
        {
            return None;
        }
        if let Some(refusal) = self.composer_send_refusal(target) {
            self.chat_runtime_mut(target)?.note_attempt(refusal);
        }
        let runtime = self.chat_runtime_mut(target)?;
        // Sent again, so it waits once more.
        runtime.end_standing(&composer_note::Standing::SendAgain);
        let session = match &mut runtime.dictation {
            Some(Pane::Session(session)) => session,
            _ => return None,
        };
        if session.phase == Phase::Finishing {
            session.send = Some(mode);
            return Some(Task::none());
        }
        let id = session.id;
        self.dictation_stop(id, Some(mode));
        Some(focus_composer(target))
    }

    /// The session dictating in `target`, if it is still listening.
    pub(super) fn dictation_listening(&mut self, target: Target) -> Option<SessionId> {
        match &self.chat_runtime_mut(target)?.dictation {
            Some(Pane::Session(session)) if session.phase != Phase::Finishing => Some(session.id),
            _ => None,
        }
    }

    /// The chat whose microphone is open, opening or listening, while it is
    /// pane `card`.
    pub(in crate::app) fn dictation_microphone_in(&self, card: CardId) -> Option<Target> {
        self.dictation_microphone()
            .filter(|target| target.card == card)
    }

    /// The chat whose microphone is open, opening or listening.
    fn dictation_microphone(&self) -> Option<Target> {
        match self.dictation_target(self.chat_ui.dictation.active?)? {
            DictationTarget::Chat(target) => Some(target),
            DictationTarget::PullRequestBody => None,
        }
    }

    /// The chat whose microphone is on while it is not, or will not be once
    /// the strip stops moving, at least half on screen: an edge of it left
    /// in view shows neither its strip nor its tab legibly.
    fn dictation_out_of_sight(&self) -> Option<Target> {
        let workspace = &self.workspace;
        self.dictation_microphone().filter(|target| {
            let card = target.card;
            if workspace.is_hidden(card)
                || workspace.visibility(card) != Some(VisibilityClass::Visible)
            {
                return true;
            }
            let Some(geometry) = workspace.card_geometry(card) else {
                return true;
            };
            // Where the camera is going, so that passing over the chat
            // on the way elsewhere does not flash the strip away.
            let viewport = workspace.viewport_width();
            let start = workspace
                .camera()
                .target()
                .clamp(0.0, workspace.geometry().max_offset(viewport));
            let shown = geometry.end.min(start + viewport) - geometry.start.max(start);
            // A chat wider than the window counts as seen when it fills it.
            shown < geometry.width().min(viewport) / 2.0
        })
    }

    /// Says the microphone is on while the chat it writes into is out of
    /// sight: in a tab scrolled away, another channel or another project.
    /// It cannot be hidden, as the status bar can, and it offers the way
    /// back to that chat and a way to stop. While the chat is in view, its
    /// own strip says this.
    pub(in crate::app) fn dictation_banner(&self) -> Option<Element<'_, Message>> {
        let target = self.dictation_out_of_sight()?;
        let title = self
            .card_state(target.card)
            .map_or("a chat", |card| self.card_display_title(card));
        let blocked = self.modal_is_open();
        Some(
            widget::container(
                widget::row::with_children(vec![
                    meter(self.chat_ui.dictation.client.level()),
                    crate::ui_controls::fade_text(format!("Microphone on: dictating into {title}"))
                        .width(Length::Fill)
                        .into(),
                    crate::ui_controls::button::quiet("Show chat")
                        .on_press_maybe((!blocked).then_some(Message::Palette(
                            crate::app::palette_ui::Action::FocusPane(target.card),
                        )))
                        .into(),
                    crate::ui_controls::button::secondary("Stop dictating")
                        .on_press(action(Action::DictationStop(target)))
                        .into(),
                ])
                .spacing(space::M)
                .align_y(Alignment::Center),
            )
            .padding([space::S, space::M])
            .width(Length::Fill)
            .class(design::surface(Some(design::sunken), [0.0; 4], false))
            .into(),
        )
    }

    fn dictation_discard_target(&mut self, target: DictationTarget) -> Task<Message> {
        let mut saved = Task::none();
        let id = match target {
            DictationTarget::Chat(chat) => {
                let Some(runtime) = self.chat_runtime_mut(chat) else {
                    return Task::none();
                };
                let Some(Pane::Session(session)) = &runtime.dictation else {
                    return Task::none();
                };
                let id = session.id;
                runtime.dictation_take_back();
                runtime.dictation = None;
                id
            }
            DictationTarget::PullRequestBody => {
                let Some(Pane::Session(session)) = &self.chat_ui.dictation.pull_request.pane else {
                    return Task::none();
                };
                let id = session.id;
                let (start, end) = (session.start, session.end);
                if let Some(dialog) = &mut self.dialogs.pull_request
                    && start.valid
                    && end.valid
                    && start.cursor.position != end.cursor.position
                {
                    attachment_draft::move_to(
                        &mut dialog.body.0,
                        text_editor::Cursor {
                            position: end.cursor.position,
                            selection: Some(start.cursor.position),
                        },
                    );
                    let _ = attachment_draft::edit(&mut dialog.body.0, text_editor::Edit::Delete);
                    saved = self.pull_request_edited();
                }
                self.chat_ui.dictation.pull_request.pane = None;
                id
            }
        };
        self.dictation_ended(id);
        self.chat_ui.dictation.client.cancel(id);
        Task::batch([
            saved,
            self.dictation_idle_later(),
            Self::dictation_focus_composer(target),
        ])
    }

    pub(super) fn dictation_discard(&mut self, target: Target) -> Task<Message> {
        self.dictation_discard_target(DictationTarget::Chat(target))
    }

    fn dictation_download_target(&mut self, target: DictationTarget) -> Task<Message> {
        let Some(Some(Pane::Consent(model))) = self.dictation_pane_mut(target) else {
            return Task::none();
        };
        let model = *model;
        let result = self.dictation_install(model.id);
        if !self.dictation_target_present(target) {
            return Task::none();
        }
        match result {
            Ok(()) => {
                if let Some(pane) = self.dictation_pane_mut(target) {
                    *pane = Some(Pane::Downloading(model));
                }
                self.dictation_set_progress(target, None);
                if target == DictationTarget::PullRequestBody {
                    self.dictation_note(target, None);
                }
            }
            Err(message) => {
                if let Some(pane) = self.dictation_pane_mut(target) {
                    *pane = None;
                }
                self.dictation_note(target, Some(message));
            }
        }
        Task::none()
    }

    /// The reader agreed to download the model.
    pub(super) fn dictation_download(&mut self, target: Target) -> Task<Message> {
        self.dictation_download_target(DictationTarget::Chat(target))
    }

    /// Starts downloading `model`, from a pane or from Settings.
    pub(in crate::app) fn dictation_install(&mut self, model: &'static str) -> Result<(), String> {
        self.settings_ui.dictation_confirm_remove = None;
        let shared = &mut self.chat_ui.dictation;
        if shared.client.installing() == Some(model) {
            return Ok(());
        }
        shared.attempted(model, None);
        shared.client.install(model)?;
        shared.progress = Some((model, 0, 0));
        Ok(())
    }

    pub(in crate::app) fn dictation_cancel_install(&mut self) {
        self.chat_ui.dictation.client.cancel_install();
        self.chat_ui.dictation.progress = None;
        if matches!(
            self.chat_ui.dictation.pull_request.pane,
            Some(Pane::Downloading(_))
        ) {
            self.chat_ui.dictation.pull_request.pane = None;
        }
        self.each_dictation_pane(|runtime| {
            if matches!(runtime.dictation, Some(Pane::Downloading(_))) {
                runtime.dictation = None;
            }
        });
    }

    pub(in crate::app) fn dictation_remove(&mut self, model: &'static str) {
        self.settings_ui.dictation_confirm_remove = None;
        // A helper holding this model would keep its files open.
        if self.chat_ui.dictation.sessions.is_empty() {
            self.chat_ui.dictation.client.release();
        }
        let shared = &mut self.chat_ui.dictation;
        let problem = shared.client.remove(model).err();
        shared.attempted(model, problem);
    }

    /// How the speech models stand, for Settings.
    pub(in crate::app) fn dictation_settings(&self) -> cagents_ui_settings::DictationSettings<'_> {
        let shared = &self.chat_ui.dictation;
        cagents_ui_settings::DictationSettings {
            available: crate::dictation::available(),
            installed: &shared.installed,
            downloading: shared.progress,
            problem: shared.problem.as_deref(),
            failed: &shared.failed,
            confirm_remove: self
                .settings_ui
                .dictation_confirm_remove
                .filter(|id| shared.installed.contains(id)),
        }
    }

    fn each_dictation_pane(&mut self, mut each: impl FnMut(&mut Runtime)) {
        for card in self.cards.values_mut() {
            if let CardRuntime::Chat(runtime) = card {
                each(runtime);
            }
        }
        for runtime in self.chat_ui.parked.values_mut() {
            each(runtime);
        }
    }

    /// Lets the helper go once it has been idle for [`KEEP_WARM`].
    fn dictation_idle_later(&self) -> Task<Message> {
        let uses = self.chat_ui.dictation.uses;
        cosmic::task::future(async move {
            tokio::time::sleep(KEEP_WARM).await;
            Message::ChatUi(Action::DictationIdle(uses))
        })
    }

    pub(super) fn dictation_idle(&mut self, uses: u64) {
        let shared = &mut self.chat_ui.dictation;
        if shared.uses == uses && shared.sessions.is_empty() {
            shared.client.release();
        }
    }

    /// A key let go: the end of push-to-talk if it is the one held. The
    /// reader may have moved to another field while holding it, and keeps
    /// typing there.
    pub(in crate::app) fn dictation_key_released(&mut self, key: keyboard::key::Physical) -> bool {
        let Some((_, since)) = self
            .chat_ui
            .dictation
            .held
            .take_if(|(held, _)| *held == key)
        else {
            return false;
        };
        if since.elapsed() < HOLD {
            return false;
        }
        let Some(id) = self.chat_ui.dictation.active else {
            return false;
        };
        let Some(target) = self.dictation_target(id) else {
            return false;
        };
        let send = self.dictation_default_send(target);
        self.dictation_stop(id, send);
        true
    }

    /// The window lost the keyboard while the shortcut was held down, so
    /// its release will not arrive: push-to-talk ends here, keeping what
    /// was said without sending it.
    pub(in crate::app) fn dictation_unfocused(&mut self) {
        if self.chat_ui.dictation.held.take().is_some()
            && let Some(id) = self.chat_ui.dictation.active
        {
            self.dictation_stop(id, None);
        }
    }

    /// Chat `card` is closing or giving way to its terminal: it stops
    /// listening at once, so the microphone never stays open for a draft
    /// nobody can see. Each session ends when the helper confirms, or when
    /// it is given up on as stuck. The pane may be gone already, with where
    /// its session wrote.
    pub(super) fn dictation_forget(&mut self, card: CardId) {
        let closed: Vec<_> = self
            .chat_ui
            .dictation
            .sessions
            .iter()
            .copied()
            .filter(|&id| match self.dictation_target(id) {
                Some(DictationTarget::Chat(target)) => target.card == card,
                Some(DictationTarget::PullRequestBody) => false,
                None => true,
            })
            .collect();
        for id in closed {
            self.dictation_cancel(id);
        }
    }

    pub(super) fn dictation_update(&mut self, update: Update) -> Task<Message> {
        match update {
            Update::Helper { generation, event } => {
                if !self.chat_ui.dictation.client.is_current(generation) {
                    return Task::none();
                }
                self.dictation_event(event)
            }
            Update::Exited {
                generation,
                problem,
            } => {
                if !self.chat_ui.dictation.client.is_current(generation) {
                    return Task::none();
                }
                self.chat_ui.dictation.client.release();
                let problem = problem
                    .as_deref()
                    .unwrap_or("Dictation stopped unexpectedly.");
                if problem == crate::dictation::VERSION_MISMATCH {
                    self.status = Some(
                        TransientNotice::warning(
                            Raised::Asked,
                            "Dictation is from a different version of cagents.",
                        )
                        .with_key(NoticeKey::WindowVersionMismatch),
                    );
                }
                self.dictation_lost(problem);
                Task::none()
            }
            Update::Install { model, event } => {
                match event {
                    InstallEvent::Progress { done, total } => {
                        // Progress queued before a cancel is not a download.
                        if self.chat_ui.dictation.client.installing() != Some(model) {
                            return Task::none();
                        }
                        self.chat_ui.dictation.progress = Some((model, done, total));
                        if matches!(
                            &self.chat_ui.dictation.pull_request.pane,
                            Some(Pane::Downloading(m)) if m.id == model
                        ) {
                            self.chat_ui.dictation.pull_request.progress = Some((done, total));
                        }
                        self.each_dictation_pane(|runtime| {
                            if matches!(&runtime.dictation, Some(Pane::Downloading(m)) if m.id == model)
                            {
                                runtime.dictation_progress = Some((done, total));
                            }
                        });
                    }
                    InstallEvent::Installed { .. } => {
                        self.chat_ui.dictation.client.installed(model);
                        self.chat_ui.dictation.progress = None;
                        self.chat_ui.dictation.installed = installed_models();
                        if let Some(Pane::Downloading(m)) = self.chat_ui.dictation.pull_request.pane
                            && m.id == model
                        {
                            self.chat_ui.dictation.pull_request.pane = Some(Pane::Ready(m));
                        }
                        self.each_dictation_pane(|runtime| {
                            if let Some(Pane::Downloading(m)) = runtime.dictation
                                && m.id == model
                            {
                                runtime.dictation = Some(Pane::Ready(m));
                            }
                        });
                    }
                    InstallEvent::Failed { message, .. } => {
                        self.chat_ui.dictation.client.installed(model);
                        self.chat_ui.dictation.progress = None;
                        let message = format!("The speech model did not download: {message}");
                        self.chat_ui
                            .dictation
                            .attempted(model, Some(message.clone()));
                        if matches!(
                            &self.chat_ui.dictation.pull_request.pane,
                            Some(Pane::Downloading(m)) if m.id == model
                        ) {
                            self.chat_ui.dictation.pull_request.pane = None;
                            self.chat_ui.dictation.pull_request.note = Some(message.clone());
                        }
                        self.each_dictation_pane(|runtime| {
                            if matches!(&runtime.dictation, Some(Pane::Downloading(m)) if m.id == model)
                            {
                                runtime.dictation = None;
                                runtime.note_attempt(message.clone());
                            }
                        });
                    }
                }
                Task::none()
            }
            Update::Removed { model, result } => {
                self.chat_ui.dictation.installed = installed_models();
                let problem = result
                    .err()
                    .map(|message| format!("The speech model was not removed: {message}"));
                self.chat_ui.dictation.attempted(model, problem);
                Task::none()
            }
        }
    }

    fn dictation_event(&mut self, event: Event) -> Task<Message> {
        let id = match event.session() {
            Some(id) => id,
            // A start the helper refused before it had a session: it is the
            // one listening now.
            None if matches!(event, Event::Error { .. }) => match self.chat_ui.dictation.active {
                Some(id) => id,
                None => return Task::none(),
            },
            None => return Task::none(),
        };
        if matches!(
            event,
            Event::Ready { .. }
                | Event::Partial { .. }
                | Event::Final { .. }
                | Event::Stopped { .. }
                | Event::Cancelled { .. }
                | Event::Error { .. }
        ) {
            self.chat_ui.dictation.answers += 1;
        }
        if !self.chat_ui.dictation.sessions.contains(&id) {
            return Task::none();
        }
        let Some(target) = self.dictation_target(id) else {
            // Its pane or dialog has closed. It ends when the helper says so;
            // until then it waits, as a cancelled session, for a stuck helper
            // to be given up on.
            if matches!(
                event,
                Event::Stopped { .. } | Event::Cancelled { .. } | Event::Error { .. }
            ) {
                self.dictation_ended(id);
                return self.dictation_idle_later();
            }
            self.dictation_cancel(id);
            return Task::none();
        };
        match event {
            Event::Listening { .. } => {
                if let Some(session) = self.dictation_session_mut(id)
                    && session.phase == Phase::Starting
                {
                    session.phase = Phase::Listening;
                }
            }
            Event::Ready { .. } => {
                if let Some(session) = self.dictation_session_mut(id) {
                    session.loaded = true;
                }
            }
            Event::Signal { present, .. } => {
                if let Some(session) = self.dictation_session_mut(id) {
                    session.silent = !present;
                }
            }
            Event::Partial { text, .. } => {
                if let Some(session) = self.dictation_session_mut(id) {
                    session.partial = text;
                }
            }
            Event::Final { text, .. } => match target {
                DictationTarget::Chat(chat) => {
                    if let Some(runtime) = self.chat_runtime_mut(chat) {
                        runtime.dictation_insert(id, &text);
                        return self.save_durable_snapshot_soon();
                    }
                }
                DictationTarget::PullRequestBody => {
                    return self.pull_request_dictation_insert(id, &text);
                }
            },
            Event::Error { kind, message, .. } => {
                self.dictation_failed(target, id, &problem(kind, &message));
                self.dictation_ended(id);
                return self.dictation_idle_later();
            }
            Event::Stopped { .. } | Event::Cancelled { .. } => {
                let (send, create) = self
                    .dictation_session(id)
                    .map_or((None, false), |session| (session.send, session.create));
                if let Some(pane) = self.dictation_pane_mut(target) {
                    *pane = None;
                }
                self.dictation_ended(id);
                let idle = self.dictation_idle_later();
                if matches!(event, Event::Cancelled { .. }) {
                    return idle;
                }
                return match (target, send) {
                    (DictationTarget::Chat(chat), Some(mode)) => {
                        Task::batch([idle, self.handle_chat_ui(Action::Submit(chat, mode))])
                    }
                    (DictationTarget::PullRequestBody, _) if create => {
                        Task::batch([idle, self.create_dictated_pull_request()])
                    }
                    _ => idle,
                };
            }
            Event::Hello { .. } | Event::Level { .. } => {}
        }
        Task::none()
    }

    /// The helper is gone: every session it held ends where it is, saying
    /// `problem`. A send that was waiting for the last words does not go.
    fn dictation_lost(&mut self, problem: &str) {
        self.chat_ui.dictation.active = None;
        self.chat_ui.dictation.held = None;
        self.chat_ui.dictation.forgotten.clear();
        for id in std::mem::take(&mut self.chat_ui.dictation.sessions) {
            if let Some(target) = self.dictation_target(id) {
                self.dictation_failed(target, id, problem);
            }
        }
    }

    /// Ends session `id` where it is, in `target`, saying `problem` and that
    /// what waited for its last words didn't go.
    fn dictation_failed(&mut self, target: DictationTarget, id: SessionId, problem: &str) {
        let Some((note, sends)) = self
            .dictation_session(id)
            .map(|session| (session.failed(problem), session.send.is_some()))
        else {
            return;
        };
        if let Some(pane) = self.dictation_pane_mut(target) {
            *pane = None;
        }
        self.dictation_note(target, Some(note));
        if let DictationTarget::Chat(chat) = target
            && let Some(runtime) = self.chat_runtime_mut(chat)
        {
            runtime.composer_notes.declined = sends;
            let _ = runtime.present();
        }
    }

    /// The last words are in, so the pull request that waited for them is
    /// created, unless GitHub may have it since: the dialog then asks to check.
    fn create_dictated_pull_request(&mut self) -> Task<Message> {
        if self
            .dialogs
            .pull_request
            .as_ref()
            .is_some_and(|dialog| !dialog.can_submit())
        {
            self.chat_ui.dictation.pull_request.note = Some(format!(
                "{NOT_CREATED} GitHub may already have it, so check there first."
            ));
            return Task::none();
        }
        self.submit_pull_request(crate::device::is_remote())
    }

    /// Forgets session `id`, which has ended.
    fn dictation_ended(&mut self, id: SessionId) {
        let shared = &mut self.chat_ui.dictation;
        shared.sessions.remove(&id);
        shared.forgotten.remove(&id);
        if shared.active == Some(id) {
            shared.active = None;
            shared.held = None;
        }
    }

    /// The helper's events, and while a session waits for the helper to end
    /// it, a watch on the helper's silence: it restarts with each result,
    /// so it fires only once the helper has said nothing for its patience.
    pub(super) fn dictation_subscription(&self) -> Subscription<Message> {
        let updates = Subscription::run_with(
            UpdateSource(self.chat_ui.dictation.client.events()),
            updates,
        )
        .map(|update| Message::ChatUi(Action::DictationUpdate(update)));
        let Some(loaded) = self.dictation_waiting() else {
            return updates;
        };
        let silence = Subscription::run_with(
            Silence {
                answers: self.chat_ui.dictation.answers,
                loaded,
            },
            silence,
        )
        .map(|answers| Message::ChatUi(Action::DictationOverdue(answers)));
        Subscription::batch([updates, silence])
    }
}

/// A wait for the helper's next result after its `answers`th.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Silence {
    answers: u64,
    /// Whether every waiting session's model has loaded.
    loaded: bool,
}

/// `answers` once the helper has been silent for [`STOP_PATIENCE`], or
/// [`LOAD_PATIENCE`] while a model is still loading.
fn silence(silence: &Silence) -> Pin<Box<dyn iced::futures::Stream<Item = u64> + Send>> {
    let Silence { answers, loaded } = *silence;
    let patience = if loaded { STOP_PATIENCE } else { LOAD_PATIENCE };
    // It keeps firing rather than ending, so a watch whose key outlives
    // a wait never sits idle when another wait begins under the same key.
    Box::pin(iced::futures::stream::unfold((), move |()| async move {
        tokio::time::sleep(patience).await;
        Some((answers, ()))
    }))
}

fn focus(target: Target, control: &str) -> Task<Message> {
    iced::widget::operation::focus(card_control_id(target.card, control)).map(cosmic::Action::App)
}

#[derive(Clone)]
struct UpdateSource(async_channel::Receiver<Update>);
impl PartialEq for UpdateSource {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}
impl Eq for UpdateSource {}
impl std::hash::Hash for UpdateSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
    }
}
fn updates(source: &UpdateSource) -> Pin<Box<dyn iced::futures::Stream<Item = Update> + Send>> {
    Box::pin(iced::futures::stream::unfold(
        source.0.clone(),
        |receiver| async move { receiver.recv().await.ok().map(|update| (update, receiver)) },
    ))
}

/// The input level as five bars, drawn from [`Level`] at its own pace:
/// levels never pass through the app's update, so the meter redraws itself
/// and nothing else is rebuilt for it.
fn meter<'a>(level: Level) -> Element<'a, Message> {
    Element::new(Meter { level })
}

struct Meter {
    level: Level,
}

/// How often a visible meter redraws: the helper reports levels about this
/// often, and a frame that changes nothing else is cheap (see the activity
/// spinner's `SPINNER_FRAME`).
const METER_FRAME: Duration = Duration::from_millis(50);
/// How often a meter looks again once it has drawn the same bars for
/// `METER_STEADY` frames: a pause or a room's steady hum draws the same
/// frame, so it costs fewer of them, and a word still moves the bars well
/// within a syllable.
const METER_QUIET_FRAME: Duration = Duration::from_millis(150);
const METER_STEADY: u8 = 4;
const METER_BARS: usize = 5;
const METER_SIZE: f32 = 16.0;

#[derive(Default)]
struct MeterState {
    /// The level drawn, eased toward the reported one so the bars fall
    /// rather than flicker between reports.
    shown: f32,
    /// Frames in a row that lit the same bars.
    steady: u8,
}

impl MeterState {
    /// Moves what is shown toward `level` for a frame, and says when to
    /// look again.
    fn advance(&mut self, level: f32) -> Duration {
        let before = bars_lit(self.shown);
        // Rise at once, fall over a few frames.
        self.shown = if level >= self.shown {
            level
        } else {
            (self.shown * 0.6 + level * 0.4).max(level)
        };
        self.steady = if bars_lit(self.shown) == before {
            self.steady.saturating_add(1)
        } else {
            0
        };
        if self.steady < METER_STEADY {
            METER_FRAME
        } else {
            METER_QUIET_FRAME
        }
    }
}

impl Widget<Message, cosmic::Theme, cosmic::Renderer> for Meter {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<MeterState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(MeterState::default())
    }

    fn size(&self) -> iced::Size<Length> {
        iced::Size::new(Length::Fixed(METER_SIZE), Length::Fixed(METER_SIZE))
    }

    fn layout(
        &mut self,
        _tree: &mut tree::Tree,
        _renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, METER_SIZE, METER_SIZE)
    }

    fn update(
        &mut self,
        tree: &mut tree::Tree,
        event: &iced::Event,
        layout: advanced::Layout<'_>,
        _cursor: iced::mouse::Cursor,
        _renderer: &cosmic::Renderer,
        _clipboard: &mut dyn advanced::Clipboard,
        shell: &mut advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        if !layout.bounds().intersects(viewport) {
            return;
        }
        if let iced::Event::Window(iced::window::Event::RedrawRequested(now)) = event {
            let next = tree
                .state
                .downcast_mut::<MeterState>()
                .advance(self.level.get());
            shell.request_redraw_at(*now + next);
        }
    }

    fn draw(
        &self,
        tree: &tree::Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        _style: &renderer::Style,
        layout: advanced::Layout<'_>,
        _cursor: iced::mouse::Cursor,
        _viewport: &iced::Rectangle,
    ) {
        use advanced::Renderer as _;
        let bounds = layout.bounds();
        let shown = tree.state.downcast_ref::<MeterState>().shown;
        let bright = design::accent_color(theme);
        let unlit = design::muted_color(theme);
        let gap = 1.5;
        let width = (bounds.width - gap * (METER_BARS - 1) as f32) / METER_BARS as f32;
        for bar in 0..METER_BARS {
            // The middle bar is tallest, as a voice meter is usually drawn.
            let reach = [0.45, 0.75, 1.0, 0.75, 0.45][bar];
            let on = lit(shown, bar);
            let height = bounds.height * reach * if on { 1.0 } else { 0.35 };
            renderer.fill_quad(
                renderer::Quad {
                    bounds: iced::Rectangle {
                        x: bounds.x + bar as f32 * (width + gap),
                        y: bounds.y + (bounds.height - height) / 2.0,
                        width,
                        height,
                    },
                    border: iced::Border {
                        radius: (width / 2.0).into(),
                        ..iced::Border::default()
                    },
                    ..renderer::Quad::default()
                },
                if on { bright } else { unlit },
            );
        }
    }
}

/// Whether `bar` is lit at the level `shown`.
fn lit(shown: f32, bar: usize) -> bool {
    shown >= (bar as f32 + 0.5) / METER_BARS as f32 * 0.8
}

/// How many bars are lit at the level `shown`; they light from the first.
fn bars_lit(shown: f32) -> usize {
    (0..METER_BARS).take_while(|&bar| lit(shown, bar)).count()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn every_failure_reads_as_a_sentence() {
        for kind in [
            ErrorKind::NoInputDevice,
            ErrorKind::InputUnavailable,
            ErrorKind::InputLost,
            ErrorKind::ModelMissing,
            ErrorKind::ModelInvalid,
            ErrorKind::Protocol,
        ] {
            let text = problem(kind, "detail");
            assert!(text.ends_with('.') || text.ends_with("detail"), "{text}");
            assert!(
                text.chars().next().is_some_and(char::is_uppercase),
                "{text}"
            );
        }
    }

    pub(in crate::app::chat_ui) const SESSION: SessionId = 7;

    /// A chat dictating into `draft`, started with the caret at `column`.
    fn dictating(draft: &str, column: usize) -> (Cagents, CardId, Target) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (card, target) = listen(&mut app, "dictation", SESSION, draft, column);
        (app, card, target)
    }

    /// Opens another chat in `app` listening as session `id`.
    fn listen(
        app: &mut Cagents,
        name: &str,
        id: SessionId,
        draft: &str,
        column: usize,
    ) -> (CardId, Target) {
        let card = super::super::tests::live_chat(app, Some(name));
        (card, listen_in(app, card, id, draft, column))
    }

    /// Session `id` listening in `card`, at `column` of `draft`.
    pub(in crate::app::chat_ui) fn listen_in(
        app: &mut Cagents,
        card: CardId,
        id: SessionId,
        draft: &str,
        column: usize,
    ) -> Target {
        let target = super::super::tests::chat_runtime(app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.replace_draft(text_editor::Content::with_text(draft));
        let here = caret(column);
        attachment_draft::move_to(&mut runtime.composer, here);
        runtime.dictation = Some(Pane::Session(Session {
            id,
            phase: Phase::Listening,
            loaded: true,
            silent: false,
            partial: String::new(),
            start: attachment_draft::Bookmark::new(here),
            end: attachment_draft::Bookmark::new(here),
            send: None,
            create: false,
            level: Level::default(),
            names: HashSet::new(),
        }));
        app.chat_ui.dictation.active = Some(id);
        app.chat_ui.dictation.sessions.insert(id);
        target
    }

    pub(in crate::app::chat_ui) fn stopped(id: SessionId) -> Event {
        Event::Stopped {
            session: id,
            stats: Default::default(),
        }
    }

    fn caret(column: usize) -> text_editor::Cursor {
        text_editor::Cursor {
            position: text_editor::Position { line: 0, column },
            selection: None,
        }
    }

    pub(in crate::app::chat_ui) fn hear(app: &mut Cagents, event: Event) {
        drop(app.dictation_event(event));
    }

    pub(in crate::app::chat_ui) fn final_text(text: &str) -> Event {
        Event::Final {
            session: SESSION,
            segment: 0,
            text: text.to_owned(),
        }
    }

    fn draft(app: &Cagents, card: CardId) -> String {
        super::super::tests::chat_runtime(app, card)
            .composer
            .text()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn what_is_said_lands_where_dictation_started_one_utterance_after_another() {
        let (mut app, card, _) = dictating("Hello world", 5);
        hear(&mut app, final_text("there"));
        assert_eq!(draft(&app, card), "Hello there world");
        // The caret was where the text went, so it follows the text.
        let runtime = super::super::tests::chat_runtime(&app, card);
        assert_eq!(runtime.composer.cursor().position.column, 11);
        hear(&mut app, final_text("again."));
        assert_eq!(draft(&app, card), "Hello there again. world");
    }

    /// An utterance continuing a sentence starts in lowercase; one starting
    /// a sentence, "I", acronyms and names heard mid-sentence keep their
    /// capital.
    #[test]
    fn dictated_text_takes_the_case_of_where_it_lands() {
        let case = |text, left| fit_case(text, left, |_| false).into_owned();
        assert_eq!(case("Ask not.", "Please draft the notes, and "), "ask not.");
        assert_eq!(case("Ask not.", ""), "Ask not.");
        assert_eq!(case("Ask not.", "   "), "Ask not.");
        for end in [
            "Done. ",
            "Done!",
            "Why?",
            "Note:",
            "He said \"go.\" ",
            "(See above.) ",
        ] {
            assert_eq!(case("Ask not.", end), "Ask not.", "after {end:?}");
        }
        assert_eq!(case("\"Ask not\"", "and "), "\"ask not\"");
        for kept in [
            "I think so.",
            "I'm sure.",
            "I\u{2019}ll go.",
            "API keys.",
            "GitHub is down.",
        ] {
            assert_eq!(case(kept, "and "), kept);
        }
        assert_eq!(case("\u{c9}t\u{e9} came.", "and "), "\u{e9}t\u{e9} came.");

        let mut names = HashSet::new();
        remember_names(&mut names, "Ask Carson. Then ask again, as I said");
        assert!(names.contains("Carson"));
        assert!(!names.contains("Ask") && !names.contains("Then") && !names.contains("I"));
        assert_eq!(
            fit_case("Carson agreed.", "and ", |word| names.contains(word)),
            "Carson agreed."
        );
        let capitals = |text| mid_sentence_capitals(text).collect::<Vec<_>>();
        assert_eq!(capitals("We asked Maria. Then left"), ["Maria"]);
        // Lines, and the Markdown that starts them, start afresh.
        assert!(capitals("- Update docs\n- Review the plan\n## Notes").is_empty());
        assert_eq!(capitals("ask Carson's team"), ["Carson"]);
        // "Dr." itself reads as a name, which keeps its capital too.
        assert_eq!(capitals("We met Dr. Lee, e.g. Rust"), ["Dr", "Lee", "Rust"]);

        for marker in [
            "- ", "  * ", "+ ", "> ", "# ", "### ", "1. ", "12) ", "- [ ] ", "- [x] ",
        ] {
            assert_eq!(
                case("Update the tests.", marker),
                "Update the tests.",
                "after {marker:?}"
            );
        }
        assert_eq!(
            case("Update the tests.", "- Fix the parser and "),
            "update the tests."
        );
        assert_eq!(case("A plan.", "and "), "a plan.");
        assert_eq!(case("'Ask not'", "and "), "'ask not'");
    }

    #[test]
    fn names_after_mid_line_markers_are_learned() {
        for marker in ["-", ">", "*", "#", "2."] {
            let mut names = HashSet::new();
            remember_names(
                &mut names,
                &format!("the fix {marker} Carson said. {marker} Then we left"),
            );
            assert_eq!(names, HashSet::from(["Carson".to_owned()]), "{marker}");
        }
    }

    #[test]
    fn punctuation_around_an_abbreviation_keeps_the_sentence_going() {
        for abbreviation in ["e.g.", "(e.g.", "Dr.,", "“Dr.”", "**Dr.**", "E.g."] {
            let left = format!("We asked {abbreviation} ");
            assert_eq!(fit_case("Someone else", &left, |_| false), "someone else");

            let mut names = HashSet::new();
            remember_names(&mut names, &format!("{left}Carson. Then we left"));
            assert!(names.contains("Carson"), "{abbreviation}");
            assert!(!names.contains("Then"), "{abbreviation}");
        }
        assert_eq!(
            fit_case("Then we left", "Did you mean Dr.?", |_| false),
            "Then we left"
        );
    }

    #[test]
    fn a_detached_closing_quote_preserves_a_sentence_boundary() {
        let names = mid_sentence_capitals("He said «\u{2009}Nora left.\u{2009}» Then we left")
            .collect::<Vec<_>>();
        assert_eq!(names, ["Nora"]);
    }

    /// In the draft, a continuation lands lowercased, and a name the
    /// draft already writes mid-sentence keeps its capital.
    #[test]
    fn a_continuation_lands_in_lowercase_and_names_keep_their_capital() {
        let (mut app, card, _) = dictating("Please draft the release notes, and ", 36);
        hear(&mut app, final_text("Ask not what your country can do."));
        assert_eq!(
            draft(&app, card),
            "Please draft the release notes, and ask not what your country can do."
        );
        hear(&mut app, final_text("Ask what you can do."));
        assert_eq!(
            draft(&app, card),
            "Please draft the release notes, and ask not what your country can do. Ask what you can do."
        );
        let (mut app, card, _) = dictating("Send it to Maria and ", 21);
        hear(&mut app, final_text("Maria will review it."));
        assert_eq!(
            draft(&app, card),
            "Send it to Maria and Maria will review it."
        );
    }

    #[test]
    fn words_said_before_other_words_are_kept_apart_from_them() {
        let (mut app, card, _) = dictating("world", 0);
        hear(&mut app, final_text("Hello"));
        assert_eq!(draft(&app, card), "Hello world");
        hear(&mut app, final_text("there"));
        assert_eq!(draft(&app, card), "Hello there world");
        drop(app.dictation_event(stopped(SESSION)));
        assert_eq!(draft(&app, card), "Hello there world");
    }

    #[test]
    fn the_last_words_of_one_chat_reach_it_after_another_starts_dictating() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (first, first_target) = listen(&mut app, "first", SESSION, "One", 3);
        drop(app.handle_chat_ui(Action::DictationStop(first_target)));
        let (second, _) = listen(&mut app, "second", SESSION + 1, "Two", 3);
        hear(&mut app, final_text("more"));
        hear(&mut app, stopped(SESSION));
        assert_eq!(draft(&app, first), "One more");
        assert_eq!(draft(&app, second), "Two");
        assert!(
            super::super::tests::chat_runtime(&app, first)
                .dictation
                .is_none()
        );
        assert_eq!(app.chat_ui.dictation.active, Some(SESSION + 1));
        assert!(super::super::tests::chat_runtime(&app, second).dictating());
    }

    #[test]
    fn a_caret_moved_elsewhere_stays_and_edits_before_the_text_move_it() {
        let (mut app, card, target) = dictating("Hello world", 11);
        hear(&mut app, final_text("one"));
        assert_eq!(draft(&app, card), "Hello world one");
        let runtime = app.chat_runtime_mut(target).unwrap();
        attachment_draft::move_to(&mut runtime.composer, caret(0));
        let change = attachment_draft::edit(
            &mut runtime.composer,
            text_editor::Edit::Paste(Arc::new("Oh, ".to_owned())),
        )
        .unwrap();
        runtime.dictation_edited(&change);
        hear(&mut app, final_text("two"));
        assert_eq!(draft(&app, card), "Oh, Hello world one two");
        // The reader's caret, after what they typed, did not jump.
        let runtime = super::super::tests::chat_runtime(&app, card);
        assert_eq!(runtime.composer.cursor().position.column, 4);
    }

    #[test]
    fn discard_takes_back_exactly_what_was_dictated() {
        let (mut app, card, target) = dictating("Hello world", 5);
        app.navigation_save = None;
        hear(&mut app, final_text("there"));
        assert!(
            app.navigation_save.take().is_some(),
            "heard words are saved"
        );
        hear(&mut app, final_text("again"));
        app.navigation_save = None;
        drop(app.handle_chat_ui(Action::DictationDiscard(target)));
        assert!(app.navigation_save.is_some(), "so is taking them back");
        assert_eq!(draft(&app, card), "Hello world");
        assert!(
            super::super::tests::chat_runtime(&app, card)
                .dictation
                .is_none()
        );
        assert!(app.chat_ui.dictation.active.is_none());
    }

    /// Each utterance is a step of the draft's undo history, and so is
    /// discarding them, so neither loses the reader's own edits.
    #[test]
    fn undo_brings_back_a_discard_then_takes_back_one_utterance_at_a_time() {
        let (mut app, card, target) = dictating("Hello world", 5);
        hear(&mut app, final_text("there"));
        hear(&mut app, final_text("again"));
        assert_eq!(draft(&app, card), "Hello there again world");
        drop(app.handle_chat_ui(Action::DictationDiscard(target)));
        assert_eq!(draft(&app, card), "Hello world");
        assert!(app.chat_runtime_mut(target).unwrap().undo_composer(false));
        assert_eq!(draft(&app, card), "Hello there again world");
        assert!(app.chat_runtime_mut(target).unwrap().undo_composer(false));
        assert_eq!(draft(&app, card), "Hello there world");
    }

    /// Undo moves text as any edit does, so where the next words go follows
    /// it: taking back a misheard utterance leaves dictation writing there.
    #[test]
    fn after_undoing_an_utterance_the_next_one_lands_in_its_place() {
        let (mut app, card, target) = dictating("Hello world", 5);
        hear(&mut app, final_text("there"));
        assert!(app.chat_runtime_mut(target).unwrap().undo_composer(false));
        assert_eq!(draft(&app, card), "Hello world");
        hear(&mut app, final_text("again"));
        assert_eq!(draft(&app, card), "Hello again world");
        // Discard takes back what this session still has in the draft.
        drop(app.handle_chat_ui(Action::DictationDiscard(target)));
        assert_eq!(draft(&app, card), "Hello world");
    }

    #[test]
    fn a_place_edited_away_sends_the_rest_to_the_end_and_discard_keeps_the_draft() {
        let (mut app, card, target) = dictating("Hello world", 5);
        hear(&mut app, final_text("there"));
        // Over the end of what dictation wrote and the start of what follows.
        let at = |column| text_editor::Position { line: 0, column };
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.composer.move_to(text_editor::Cursor {
            position: at("Hello there w".len()),
            selection: Some(at("Hello ther".len())),
        });
        runtime.composer_action(text_editor::Action::Edit(text_editor::Edit::Paste(
            Arc::new("apy W".into()),
        )));
        hear(&mut app, final_text("again"));
        assert_eq!(draft(&app, card), "Hello therapy World again");
        drop(app.handle_chat_ui(Action::DictationDiscard(target)));
        assert_eq!(draft(&app, card), "Hello therapy World again");
    }

    /// A name picked from the menu while listening is the person's own.
    #[test]
    fn discard_keeps_a_name_picked_while_dictating_and_the_rest_follows_it() {
        let (mut app, card, target) = dictating("", 0);
        hear(&mut app, final_text("Look at"));
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.name_in_draft("@notes.md", super::super::completion::Kind::File);
        assert!(runtime.dictating());
        assert_eq!(draft(&app, card), "Look at @notes.md");
        hear(&mut app, final_text("again"));
        assert_eq!(draft(&app, card), "Look at @notes.md again");
        drop(app.handle_chat_ui(Action::DictationDiscard(target)));
        assert_eq!(draft(&app, card), "Look at @notes.md again");
    }

    /// A picture or a paste can land while someone dictates. Only the words
    /// they said go with Discard.
    #[test]
    fn discard_keeps_what_landed_while_dictating() {
        fn land(app: &mut Cagents, target: Target, column: usize) {
            let runtime = app.chat_runtime_mut(target).unwrap();
            let applied = runtime.apply_attachment_insert(
                caret(column),
                "pasted ",
                Vec::new(),
                Default::default(),
            );
            assert!(matches!(applied, draft_input::AppliedInput::Text(_)));
        }

        // Before anything was said: the words follow it.
        let (mut app, card, target) = dictating("", 0);
        land(&mut app, target, 0);
        hear(&mut app, final_text("Look at this"));
        assert_eq!(draft(&app, card), "pasted look at this");
        drop(app.handle_chat_ui(Action::DictationDiscard(target)));
        assert_eq!(draft(&app, card).trim_end(), "pasted");

        // Where the first words went, once they were written.
        let (mut app, card, target) = dictating("", 0);
        hear(&mut app, final_text("Look at"));
        land(&mut app, target, 0);
        hear(&mut app, final_text("this"));
        assert_eq!(draft(&app, card), "pasted Look at this");
        drop(app.handle_chat_ui(Action::DictationDiscard(target)));
        assert_eq!(draft(&app, card).trim_end(), "pasted");

        // Among them: the next words still go where dictation was writing.
        let (mut app, card, target) = dictating("", 0);
        hear(&mut app, final_text("Look at"));
        land(&mut app, target, "Look ".len());
        hear(&mut app, final_text("this"));
        assert_eq!(draft(&app, card), "Look pasted at this");
        drop(app.handle_chat_ui(Action::DictationDiscard(target)));
        assert_eq!(draft(&app, card), "Look pasted at this");

        // Over the first of them.
        let (mut app, card, target) = dictating("", 0);
        hear(&mut app, final_text("Look at"));
        let runtime = app.chat_runtime_mut(target).unwrap();
        let mut look = caret(0);
        look.selection = Some(caret("Look".len()).position);
        let applied = runtime.apply_attachment_insert(look, "See", Vec::new(), Default::default());
        assert!(matches!(applied, draft_input::AppliedInput::Text(_)));
        drop(app.handle_chat_ui(Action::DictationDiscard(target)));
        assert_eq!(draft(&app, card), "See at");
    }

    #[test]
    fn partials_show_until_their_utterance_is_written_and_other_sessions_are_ignored() {
        let (mut app, card, _) = dictating("", 0);
        hear(
            &mut app,
            Event::Partial {
                session: SESSION,
                segment: 0,
                text: "hel".to_owned(),
            },
        );
        hear(
            &mut app,
            Event::Final {
                session: SESSION + 1,
                segment: 0,
                text: "stale".to_owned(),
            },
        );
        let session = |app: &Cagents| match &super::super::tests::chat_runtime(app, card).dictation
        {
            Some(Pane::Session(session)) => session.partial.clone(),
            _ => panic!("still dictating"),
        };
        assert_eq!(session(&app), "hel");
        assert_eq!(draft(&app, card), "");
        hear(&mut app, final_text("Hello."));
        assert_eq!(session(&app), "");
        assert_eq!(draft(&app, card), "Hello.");
    }

    #[test]
    fn stopping_keeps_the_draft_and_a_failure_says_why() {
        let (mut app, card, target) = dictating("Hello", 5);
        drop(app.handle_chat_ui(Action::DictationStop(target)));
        assert!(!super::super::tests::chat_runtime(&app, card).dictating());
        hear(&mut app, final_text("world"));
        hear(
            &mut app,
            Event::Stopped {
                session: SESSION,
                stats: Default::default(),
            },
        );
        let runtime = super::super::tests::chat_runtime(&app, card);
        assert_eq!(draft(&app, card), "Hello world");
        assert!(runtime.dictation.is_none());
        assert!(app.chat_ui.dictation.active.is_none());

        let (mut app, card, _) = dictating("Hello", 5);
        hear(
            &mut app,
            Event::Error {
                session: Some(SESSION),
                kind: ErrorKind::InputLost,
                message: "gone".to_owned(),
            },
        );
        let runtime = super::super::tests::chat_runtime(&app, card);
        assert!(runtime.dictation.is_none());
        assert_eq!(
            runtime.composer_note(),
            Some("The microphone was disconnected, so dictation stopped.")
        );
    }

    #[test]
    fn sending_while_dictating_sends_once_the_last_words_are_in() {
        let (mut app, card, target) = dictating("Hello", 5);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        // Nothing goes before the last words arrive.
        assert_eq!(draft(&app, card), "Hello");
        assert!(!super::super::tests::chat_runtime(&app, card).dictating());
        hear(&mut app, final_text("world"));
        hear(&mut app, stopped(SESSION));
        assert_eq!(draft(&app, card), "");
    }

    /// A microphone lost while a send waits for the last words says that the
    /// message didn't go, in the chat and wherever the window speaks for one
    /// that isn't shown.
    #[test]
    fn a_send_that_dictation_failed_says_that_it_did_not_go() {
        let (mut app, card, target) = dictating("Hello", 5);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert!(super::super::tests::chat_runtime(&app, card).send_under_way());
        assert_eq!(app.refused_send_reason(card), None);
        hear(
            &mut app,
            Event::Error {
                session: Some(SESSION),
                kind: ErrorKind::InputLost,
                message: "gone".to_owned(),
            },
        );
        assert_eq!(draft(&app, card), "Hello");
        assert!(!super::super::tests::chat_runtime(&app, card).send_under_way());
        let said =
            "The microphone was disconnected, so dictation stopped. Your message wasn't sent.";
        assert_eq!(
            app.refused_send_reason(card),
            Some((false, said.to_owned()))
        );
    }

    /// Enter while dictating into a draft that can't go now says why at
    /// once. The last words still land in the draft, which is kept unsent,
    /// and the reason is still there after them.
    #[test]
    fn sending_a_draft_that_cannot_go_while_dictating_says_why_and_keeps_the_words() {
        let (mut app, card, target) = dictating("Hello", 5);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.disconnected = true;
        // Without a conversation to go back to, sending can't connect it.
        runtime.session.launch.session_id = None;
        let said = |app: &Cagents| {
            super::super::tests::chat_runtime(app, card)
                .composer_note()
                .is_some_and(|note| note.starts_with("Press Retry above, then send."))
        };
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert!(said(&app));
        hear(&mut app, final_text("world"));
        hear(&mut app, stopped(SESSION));
        let runtime = super::super::tests::chat_runtime(&app, card);
        assert_eq!(draft(&app, card), "Hello world");
        assert!(runtime.dictation.is_none());
        assert!(runtime.commands.is_idle());
        assert!(said(&app), "{:?}", runtime.composer_note());
    }

    /// A helper that never says a stopped session ended does not leave the
    /// draft waiting: once its recognizer has been silent for every session,
    /// each session it held ends, keeps what was written and says the end
    /// may be missing. Results still arriving, for this session or another
    /// ahead of it, put that off; a send that was waiting does not go.
    #[test]
    fn a_stop_the_helper_never_confirms_ends_after_a_silence() {
        let (mut app, card, target) = dictating("Hello", 5);
        // Listening waits for nobody: no watch on the helper's silence.
        assert_eq!(app.dictation_waiting(), None);
        drop(app.handle_chat_ui(Action::DictationStop(target)));
        assert_eq!(app.dictation_waiting(), Some(true));
        let (other, other_target) = listen(&mut app, "other", 8, "Hi", 2);
        app.chat_runtime_mut(other_target)
            .and_then(|runtime| runtime.session_mut(8))
            .unwrap()
            .loaded = false;
        drop(app.handle_chat_ui(Action::DictationStop(other_target)));
        // A model still loading is given longer.
        assert_eq!(app.dictation_waiting(), Some(false));
        hear(&mut app, final_text("world"));
        // A watch begun before the last words arrived: not yet.
        app.dictation_overdue(0);
        for card in [card, other] {
            assert!(
                super::super::tests::chat_runtime(&app, card)
                    .dictation
                    .is_some()
            );
        }
        app.dictation_overdue(1);
        for card in [card, other] {
            let runtime = super::super::tests::chat_runtime(&app, card);
            assert!(runtime.dictation.is_none());
            assert_eq!(runtime.composer_note(), Some(STUCK));
        }
        assert_eq!(draft(&app, card), "Hello world");
        assert!(app.chat_ui.dictation.sessions.is_empty());
        assert_eq!(app.dictation_waiting(), None);
        // Its late word, if it ever comes, changes nothing.
        hear(&mut app, stopped(SESSION));
        assert_eq!(draft(&app, card), "Hello world");

        // A send that was waiting stays a draft, and the note says so.
        let (mut app, card, target) = dictating("Hello", 5);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        app.dictation_overdue(0);
        assert_eq!(draft(&app, card), "Hello");
        let note = super::super::tests::chat_runtime(&app, card)
            .composer_note()
            .map(str::to_owned);
        assert!(note.is_some_and(
            |note| note.starts_with(STUCK) && note.ends_with("Your message wasn't sent.")
        ));
    }

    /// A chat that closes while it listens cancels its session, which the
    /// helper holds until it confirms. A helper that never does is given up
    /// on like one that never confirms a stop, rather than kept loaded.
    #[test]
    fn a_chat_closed_while_listening_lets_a_stuck_helper_go() {
        let (mut app, card, _) = dictating("Hello", 5);
        app.chat_forget(card);
        assert!(app.chat_ui.dictation.active.is_none());
        assert!(!app.chat_ui.dictation.sessions.is_empty());
        assert_eq!(app.dictation_waiting(), Some(true));
        app.dictation_overdue(0);
        assert!(app.chat_ui.dictation.sessions.is_empty());
        assert!(app.chat_ui.dictation.forgotten.is_empty());
        assert_eq!(app.dictation_waiting(), None);

        // A helper that confirms ends the wait itself.
        let (mut app, card, _) = dictating("Hello", 5);
        app.chat_forget(card);
        hear(&mut app, Event::Cancelled { session: SESSION });
        assert!(app.chat_ui.dictation.forgotten.is_empty());
        assert_eq!(app.dictation_waiting(), None);

        // Once its pane is gone, only the helper's word that it ended ends
        // it: the microphone's news of speech is no such word, and it goes
        // on waiting until the helper is given up on.
        let (mut app, card, _) = dictating("Hello", 5);
        app.chat_forget(card);
        app.cards.remove(&card);
        hear(
            &mut app,
            Event::Signal {
                session: SESSION,
                present: true,
            },
        );
        assert_eq!(app.dictation_waiting(), Some(true));
        app.dictation_overdue(0);
        assert!(app.chat_ui.dictation.sessions.is_empty());
    }

    #[test]
    fn sending_while_the_last_words_are_on_their_way_waits_for_them() {
        let (mut app, card, target) = dictating("Hello", 5);
        drop(app.handle_chat_ui(Action::DictationStop(target)));
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert_eq!(draft(&app, card), "Hello");
        hear(&mut app, final_text("world"));
        hear(&mut app, stopped(SESSION));
        assert_eq!(draft(&app, card), "");
    }

    /// Enter while dictating sends the message as it stood with its last
    /// words. What changes before those arrive, or starts loading, is for
    /// another Send: the message stays, says so, and goes when sent again.
    #[test]
    fn a_change_before_the_last_words_arrive_keeps_the_message_to_send_again() {
        let _admission = attachment_draft::test_admission();
        type Change = fn(Target) -> Action;
        let changes: [(&str, Change, &str); 3] = [
            (
                "typed",
                |target| {
                    Action::Composer(
                        target,
                        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(
                            " and more".into(),
                        ))),
                    )
                },
                "Hello there world and more",
            ),
            (
                "undone",
                |target| Action::ComposerUndo(target, false),
                "Hello world",
            ),
            ("pasted", Action::Paste, "Hello there world"),
        ];
        for (change, act, kept) in changes {
            let (mut app, card, target) = dictating("Hello", 5);
            hear(&mut app, final_text("there"));
            drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
            drop(app.handle_chat_ui(act(target)));
            hear(&mut app, final_text("world"));
            hear(&mut app, stopped(SESSION));
            let runtime = super::super::tests::chat_runtime(&app, card);
            assert_eq!(draft(&app, card), kept, "{change}");
            assert!(runtime.commands.is_idle(), "{change}");
            assert_eq!(
                runtime.composer_note(),
                Some(attachment_inserts::SEND_AGAIN),
                "{change}"
            );
        }

        // Enter again, before the last words are in, covers the change.
        let (mut app, card, target) = dictating("Hello", 5);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        drop(app.handle_chat_ui(Action::Composer(
            target,
            text_editor::Action::Edit(text_editor::Edit::Insert('!')),
        )));
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert_eq!(
            super::super::tests::chat_runtime(&app, card).composer_note(),
            None
        );
        hear(&mut app, stopped(SESSION));
        assert_eq!(draft(&app, card), "");
    }

    /// A paste already on its way at Enter belongs to that message, so its
    /// arrival doesn't stop the Send.
    #[test]
    fn a_paste_already_loading_at_enter_goes_with_the_dictated_message() {
        let _admission = attachment_draft::test_admission();
        let (mut app, card, target) = dictating("Hello", 5);
        let paste = app.chat_runtime_mut(target).unwrap().begin_text_paste();
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        drop(app.handle_chat_ui(Action::PastedText(paste, Ok(Some(" pasted".into())))));
        assert!(
            app.chat_runtime(target)
                .unwrap()
                .has_deferred_dictation_send()
        );
        hear(&mut app, final_text("world"));
        hear(&mut app, stopped(SESSION));
        assert_eq!(draft(&app, card), "");
    }

    /// An earlier message can't take the place of the draft whose last words
    /// are still coming: they would land in it, and it would be sent instead.
    #[test]
    fn an_earlier_message_waits_for_the_last_dictated_words() {
        let (mut app, card, target) = dictating("Hello", 5);
        app.chat_runtime_mut(target)
            .unwrap()
            .history
            .seed_texts(&["Earlier"]);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        drop(app.handle_chat_ui(Action::HistoryOlder(target)));
        assert_eq!(draft(&app, card), "Hello");
        assert_eq!(
            super::super::tests::chat_runtime(&app, card).composer_note(),
            Some("Finish dictating, or discard it, to recall earlier messages.")
        );
        hear(&mut app, final_text("world"));
        assert_eq!(draft(&app, card), "Hello world");
        hear(&mut app, stopped(SESSION));
        assert_eq!(draft(&app, card), "");
    }

    /// A chat that reconnects is addressed anew, with its draft in place.
    /// Dictation goes on in it, and a Send waiting for the last words goes.
    #[test]
    fn dictation_goes_on_in_a_chat_that_reconnects() {
        for sends in [false, true] {
            let (mut app, card, old) = dictating("Hello", 5);
            if sends {
                drop(app.handle_chat_ui(Action::Submit(old, PromptMode::Send)));
            }
            let target = app.chat_ui.next_target(card);
            app.chat_runtime_mut(old).unwrap().retarget(target);
            if !sends {
                assert_eq!(app.dictation_microphone_in(card), Some(target));
            }
            hear(&mut app, final_text("world"));
            assert_eq!(draft(&app, card), "Hello world");
            drop(app.handle_chat_ui(Action::DictationStop(target)));
            hear(&mut app, stopped(SESSION));
            assert!(
                super::super::tests::chat_runtime(&app, card)
                    .dictation
                    .is_none()
            );
            assert!(app.chat_ui.dictation.sessions.is_empty());
            assert!(app.chat_ui.dictation.active.is_none());
            assert_eq!(draft(&app, card), if sends { "" } else { "Hello world" });
        }
    }

    /// A new chat being dictated into, or with a paste still loading, is in
    /// use before any of it is written: going elsewhere leaves it be.
    #[test]
    fn leaving_a_new_chat_keeps_what_is_on_its_way_into_it() {
        let _admission = attachment_draft::test_admission();
        for dictated in [true, false] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            drop(app.navigate_to_worktree("/workspace/chat-fixture".into(), true));
            let card = app.workspace.focused().unwrap();
            assert!(app.chat_is_unused_default(card));
            let _loading = if dictated {
                listen_in(&mut app, card, SESSION, "", 0);
                None
            } else {
                let target = super::super::tests::chat_runtime(&app, card).target;
                let runtime = app.chat_runtime_mut(target).unwrap();
                Some(runtime.begin_clipboard_input().unwrap())
            };
            drop(app.navigate_to_worktree("/workspace/elsewhere".into(), true));
            assert!(app.card_state(card).is_some(), "dictated: {dictated}");
            if dictated {
                hear(&mut app, final_text("Fix the build."));
                assert_eq!(draft(&app, card), "Fix the build.");
            } else {
                let runtime = super::super::tests::chat_runtime(&app, card);
                assert_eq!(runtime.attachment_inserts.count(), 1);
            }
        }
    }

    /// A draft kept beside the pane another conversation took is still the
    /// one being dictated into, and closing that pane leaves it be.
    #[test]
    fn dictation_follows_its_draft_to_another_pane() {
        let (mut app, card, old) = dictating("Hello", 5);
        let kept = CardId::new();
        let target = app.chat_ui.next_target(kept);
        app.chat_runtime_mut(old).unwrap().retarget(target);
        let runtime = app.cards.remove(&card).unwrap();
        app.cards.insert(kept, runtime);
        app.chat_forget(card);
        assert_eq!(app.dictation_microphone_in(card), None);
        assert_eq!(app.dictation_microphone_in(kept), Some(target));
        hear(&mut app, final_text("world"));
        assert_eq!(draft(&app, kept), "Hello world");
        app.chat_forget(kept);
        assert!(app.chat_ui.dictation.active.is_none());
        assert!(app.chat_ui.dictation.forgotten.contains(&SESSION));
    }

    #[test]
    fn an_unknown_choice_falls_back_to_the_default_model() {
        assert_eq!(chosen_model("gone").id, catalog::DEFAULT);
        assert_eq!(
            chosen_model("parakeet-tdt-0.6b-v2").id,
            "parakeet-tdt-0.6b-v2"
        );
    }

    /// A meter showing the same bars, in a pause or over a room's steady
    /// hum, looks again less often, and goes back to every frame as soon
    /// as the bars move.
    #[test]
    fn a_steady_meter_redraws_less_often_until_the_level_moves() {
        let mut meter = MeterState::default();
        for hum in [0.1, 0.0] {
            let frames: Vec<_> = (0..8).map(|_| meter.advance(hum)).collect();
            assert_eq!(frames.last(), Some(&METER_QUIET_FRAME), "{hum}");
            assert!(frames.contains(&METER_FRAME), "{hum}");
        }
        assert_eq!(
            meter.advance(0.9),
            METER_FRAME,
            "a word lights bars at once"
        );
        assert_eq!(bars_lit(meter.shown), METER_BARS);
    }

    /// Escape stops listening; pressed again while the last words arrive,
    /// it does nothing rather than reach past dictation to stop the turn.
    #[test]
    fn escape_while_the_last_words_arrive_leaves_the_turn_running() {
        use keyboard::key::Named;
        let renderer = crate::app::tests::headless_renderer();
        let (mut app, card, target) = dictating("Fix the build", 13);
        let mut snapshot = (*super::super::tests::chat_runtime(&app, card).snapshot).clone();
        snapshot.generation += 1;
        snapshot.busy = true;
        super::super::show_chat_snapshot_for_test(&mut app, card, snapshot);
        let escape = |app: &Cagents| {
            super::super::tests::composer_key_messages(
                app,
                card,
                760.0,
                super::super::tests::permission_key(Named::Escape, keyboard::Modifiers::empty()),
                &renderer,
            )
        };
        let messages = escape(&app);
        assert!(
            matches!(
                messages.as_slice(),
                [Message::ChatUi(Action::DictationStop(_))]
            ),
            "{messages:?}"
        );
        for message in messages {
            drop(app.update(message));
        }
        assert!(!super::super::tests::chat_runtime(&app, card).dictating());
        let messages = escape(&app);
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, Message::ChatUi(Action::Interrupt(_)))),
            "{messages:?}"
        );
        for message in messages {
            drop(app.update(message));
        }
        assert!(
            app.chat_runtime_mut(target)
                .unwrap()
                .session_mut(SESSION)
                .is_some()
        );
        // Once the last words are in, Escape is the turn's again.
        drop(app.dictation_event(stopped(SESSION)));
        let messages = escape(&app);
        assert!(
            matches!(messages.as_slice(), [Message::ChatUi(Action::Interrupt(_))]),
            "{messages:?}"
        );
    }

    /// A chat that closes, or gives way to its terminal, stops listening
    /// at once; the helper's word that the session ended finds no pane.
    #[test]
    fn a_chat_that_closes_stops_listening() {
        let (mut app, card, _) = dictating("Fix the build", 13);
        app.chat_forget(card);
        assert!(app.chat_ui.dictation.active.is_none());
        drop(app.dictation_event(Event::Cancelled { session: SESSION }));
        assert!(app.chat_ui.dictation.sessions.is_empty());
    }

    /// The microphone being on is never out of sight: the chat's tab says
    /// so while it shows, and the window says so, with a way back and a way
    /// to stop, while it does not. Stopping ends both.
    #[test]
    fn an_open_microphone_shows_from_anywhere_until_it_stops() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (card, target) = listen(&mut app, "dictation", SESSION, "Fix", 3);
        let other = super::super::tests::live_chat(&mut app, Some("reading"));
        app.workspace.resize_viewport(1600.0);
        drop(app.workspace.focus(card));
        assert_eq!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        assert_eq!(app.dictation_microphone_in(card), Some(target));
        assert_eq!(app.dictation_microphone_in(other), None);
        assert_eq!(app.dictation_out_of_sight(), None);

        // Another chat that fills the window is read: the dictating one is
        // scrolled away, or no more than an edge of it shows.
        app.workspace.resize_viewport(500.0);
        for pane in [card, other] {
            drop(app.workspace.set_card_width(pane, CardWidth::Fraction(1.0)));
        }
        drop(app.workspace.focus(other));
        assert_eq!(app.dictation_out_of_sight(), Some(target));
        assert_eq!(app.dictation_microphone_in(card), Some(target));
        drop(app.workspace.focus(card));
        assert_eq!(app.dictation_out_of_sight(), None);
        // Its tab put away.
        drop(app.workspace.focus(other));
        drop(app.workspace.hide_card(card));
        assert_ne!(
            app.workspace.visibility(card),
            Some(VisibilityClass::Visible)
        );
        assert_eq!(app.dictation_out_of_sight(), Some(target));
        assert_eq!(app.dictation_microphone_in(card), Some(target));

        // Stopped from the banner, it leaves the keyboard where it is.
        let task = app.handle_chat_ui(Action::DictationStop(target));
        let composer = card_control_id(card, "chat-composer");
        assert_eq!(
            crate::app::tests::task_focuses(task, &composer),
            (false, true)
        );
        assert_eq!(app.dictation_out_of_sight(), None);
        assert_eq!(app.dictation_microphone_in(card), None);
    }

    /// Stop pressed beside a message box in view returns there.
    #[test]
    fn stopping_in_view_returns_to_the_message_box() {
        let (mut app, card, target) = dictating("Fix the build", 13);
        app.workspace.resize_viewport(1600.0);
        drop(app.workspace.focus(card));
        assert_eq!(app.dictation_out_of_sight(), None);
        let task = app.handle_chat_ui(Action::DictationStop(target));
        let composer = card_control_id(card, "chat-composer");
        assert!(crate::app::tests::task_focuses(task, &composer).0);
    }

    /// The shortcut can be let go after moving to another field: what was
    /// said still lands in the chat it was said to, and the keyboard stays
    /// in the field in use.
    #[test]
    fn letting_go_of_push_to_talk_leaves_the_keyboard_where_it_is() {
        let key = keyboard::key::Physical::Code(keyboard::key::Code::F9);
        let (mut app, card, target) = dictating("Fix the build", 13);
        app.chat_ui.dictation.held = Some((key, Instant::now() - HOLD));
        let (task, _) = app.answer_key(
            keyboard::Event::KeyReleased {
                key: keyboard::Key::Named(keyboard::key::Named::F9),
                modified_key: keyboard::Key::Named(keyboard::key::Named::F9),
                physical_key: key,
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
            },
            false,
            false,
        );
        let composer = card_control_id(card, "chat-composer");
        assert_eq!(
            crate::app::tests::task_focuses(task, &composer),
            (false, true)
        );
        assert!(!super::super::tests::chat_runtime(&app, card).dictating());
        drop(app.dictation_event(final_text("today")));
        assert_eq!(
            app.chat_runtime_mut(target)
                .unwrap()
                .composer
                .text()
                .trim_end(),
            "Fix the build today"
        );
    }

    /// A dialog that opens while the shortcut is held has the keys pressed
    /// from then on. Letting go of this one still ends push-to-talk.
    #[test]
    fn letting_go_of_push_to_talk_under_a_dialog_stops_the_microphone() {
        use crate::app::overlay_stack::ModalLayer;
        let key = keyboard::key::Physical::Code(keyboard::key::Code::F9);
        let dialogs: [(ModalLayer, fn(&mut Cagents)); 5] = [
            (
                ModalLayer::AutomationApproval,
                crate::app::automation_approval::tests::ask,
            ),
            (ModalLayer::TransientWorkClose, |app| {
                app.dialogs.transient_work_close = Some(cosmic::iced::window::Id::unique());
            }),
            (ModalLayer::DaemonHealth, |app| {
                app.daemon_health_ui.confirmation = true;
            }),
            (ModalLayer::Device, |app| app.device_ui.open = true),
            (ModalLayer::Resume, |app| app.resume_ui.open = true),
        ];
        for (layer, open) in dialogs {
            let (mut app, card, _) = dictating("Fix the build", 13);
            app.chat_ui.dictation.held = Some((key, Instant::now() - HOLD));
            open(&mut app);
            assert_eq!(app.top_modal(), Some(layer));
            drop(app.update(Message::KeyEvent {
                event: keyboard::Event::KeyReleased {
                    key: keyboard::Key::Named(keyboard::key::Named::F9),
                    modified_key: keyboard::Key::Named(keyboard::key::Named::F9),
                    physical_key: key,
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                },
                captured: false,
            }));
            assert!(app.chat_ui.dictation.held.is_none(), "{layer:?}");
            assert!(
                !super::super::tests::chat_runtime(&app, card).dictating(),
                "{layer:?}"
            );
            assert_eq!(app.top_modal(), Some(layer), "the dialog stays");
        }
    }

    /// Leaving the window while holding the shortcut ends push-to-talk,
    /// since the release never comes, and keeps the words without sending
    /// them even when stopping sends.
    #[test]
    fn leaving_the_window_mid_push_to_talk_stops_without_sending() {
        let (mut app, _, target) = dictating("Fix the build", 13);
        app.settings.dictation_sends = true;
        app.chat_ui.dictation.held = Some((
            keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            std::time::Instant::now(),
        ));
        app.dictation_unfocused();
        assert!(app.chat_ui.dictation.held.is_none());
        assert!(app.chat_ui.dictation.active.is_none());
        let session = app
            .chat_runtime_mut(target)
            .unwrap()
            .session_mut(SESSION)
            .unwrap();
        assert!(session.phase == Phase::Finishing && session.send.is_none());
        // Without the key held, losing the window leaves dictation going.
        let (mut app, card, _) = dictating("Fix the build", 13);
        app.dictation_unfocused();
        assert!(super::super::tests::chat_runtime(&app, card).dictating());
    }

    /// Session `id` listening at the end of the open dialog's description.
    fn listen_in_dialog(app: &mut Cagents, id: SessionId) {
        let body = &mut app.dialogs.pull_request.as_mut().unwrap().body.0;
        let end = last_position(body);
        attachment_draft::move_to(
            body,
            text_editor::Cursor {
                position: end,
                selection: None,
            },
        );
        let here = attachment_draft::Bookmark::capture(body);
        let level = app.chat_ui.dictation.client.level();
        app.chat_ui.dictation.pull_request.pane = Some(Pane::Session(Session {
            id,
            phase: Phase::Listening,
            loaded: true,
            silent: false,
            partial: String::new(),
            start: here,
            end: here,
            send: None,
            create: false,
            level,
            names: HashSet::new(),
        }));
        app.chat_ui.dictation.active = Some(id);
        app.chat_ui.dictation.sessions.insert(id);
    }

    /// The create pull request dialog, described as "Summary:" with the rest
    /// being dictated.
    fn describing() -> Cagents {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let dialog = crate::app::PullRequestDialog {
            body: "Summary:".into(),
            ..crate::app::tests::pull_request_test_dialog()
        };
        crate::app::tests::authorize_pull_request_test(&mut app, &dialog);
        app.dialogs.pull_request = Some(dialog);
        listen_in_dialog(&mut app, SESSION);
        app
    }

    /// The open dialog's description.
    fn description(app: &Cagents) -> Option<String> {
        let dialog = app.dialogs.pull_request.as_ref()?;
        Some(dialog.body.0.text().trim_end().to_owned())
    }

    #[test]
    fn pull_request_dialog_dictation_inserts_discards_and_forgets_on_close() {
        let mut app = describing();

        // Partial text displays in the strip and Final text lands cleanly spaced in the body.
        hear(
            &mut app,
            Event::Partial {
                session: SESSION,
                segment: 1,
                text: "extends dictation".into(),
            },
        );
        assert!(app.pull_request_dictation_view().is_some());
        hear(&mut app, final_text("Extends dictation to pull requests."));
        assert_eq!(
            description(&app).as_deref(),
            Some("Summary: Extends dictation to pull requests.")
        );

        // Discard takes back only the dictated span, leaving the prior text intact.
        drop(app.pull_request_dictation_discard());
        assert_eq!(description(&app).as_deref(), Some("Summary:"));
        assert!(app.chat_ui.dictation.active.is_none());
        assert!(app.chat_ui.dictation.pull_request.pane.is_none());

        // The shortcut the microphone names answers in the dialog, over a
        // window with no chat in front.
        listen_in_dialog(&mut app, SESSION + 2);
        app.settings.keyboard_shortcuts.dictate = vec!["Ctrl+Shift+Space".into()];
        let chord = crate::app::tests::KeyPress::character(" ")
            .code(keyboard::key::Code::Space)
            .modifiers(keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT);
        drop(app.update(chord.message(true)));
        assert!(matches!(
            &app.chat_ui.dictation.pull_request.pane,
            Some(Pane::Session(session)) if session.phase == Phase::Finishing
        ));

        // Cancelling the dialog forgets any active PR dictation session, and
        // keeps the words that showed with the rest of the description.
        listen_in_dialog(&mut app, SESSION + 1);
        hear(
            &mut app,
            Event::Partial {
                session: SESSION + 1,
                segment: 1,
                text: "Faster start".into(),
            },
        );
        drop(app.update(Message::CancelDialog));
        assert!(app.dialogs.pull_request.is_none());
        assert!(app.chat_ui.dictation.active.is_none());
        assert!(app.chat_ui.dictation.pull_request.pane.is_none());
        assert!(app.chat_ui.dictation.forgotten.contains(&(SESSION + 1)));
        assert_eq!(
            app.unsent_text().pull_requests[0].body.trim_end(),
            "Summary: Faster start"
        );
    }

    /// Create while the description is being dictated waits for its last
    /// words, so none of it is missing from the pull request.
    #[test]
    fn creating_a_pull_request_while_dictating_waits_for_the_last_words() {
        let mut app = describing();
        drop(app.update(Message::SubmitPullRequest));
        assert_eq!(description(&app).as_deref(), Some("Summary:"));
        assert!(app.chat_ui.dictation.active.is_none(), "stopped listening");
        hear(&mut app, final_text("Faster start."));
        hear(&mut app, stopped(SESSION));
        assert!(app.dialogs.pull_request.is_none(), "sent");
        let unsent = app.unsent_text();
        let sent = &unsent.pull_requests[0];
        assert_eq!(sent.body.trim_end(), "Summary: Faster start.");
        assert!(sent.sent);

        // Changed meanwhile, it stays to be created again, and says so.
        let mut app = describing();
        drop(app.update(Message::SubmitPullRequest));
        drop(app.update(Message::PullRequestTitleChanged("Start faster".into())));
        hear(&mut app, final_text("Faster start."));
        hear(&mut app, stopped(SESSION));
        assert_eq!(description(&app).as_deref(), Some("Summary: Faster start."));
        assert!(app.chat_ui.dictation.pull_request.note.is_some());
        drop(app.update(Message::SubmitPullRequest));
        assert!(
            app.dialogs.pull_request.is_none(),
            "nothing left to wait for"
        );

        // GitHub may have it already, which is to be checked again.
        let mut app = describing();
        app.dialogs
            .pull_request
            .as_mut()
            .unwrap()
            .retry_confirmation = Some(true);
        drop(app.update(Message::SubmitPullRequest));
        drop(app.update(Message::PullRequestRetryConfirmed(false)));
        hear(&mut app, final_text("Faster start."));
        hear(&mut app, stopped(SESSION));
        assert_eq!(description(&app).as_deref(), Some("Summary: Faster start."));
        let note = &app.chat_ui.dictation.pull_request.note;
        assert!(
            note.as_ref()
                .is_some_and(|note| note.starts_with(NOT_CREATED)),
            "{note:?}"
        );

        // Without its last words it isn't created, and says that too.
        let failed = Event::Error {
            session: Some(SESSION),
            kind: ErrorKind::InputLost,
            message: "gone".to_owned(),
        };
        for failure in [Some(failed), None] {
            let mut app = describing();
            drop(app.update(Message::SubmitPullRequest));
            match failure {
                Some(event) => hear(&mut app, event),
                None => app.dictation_overdue(0),
            }
            assert_eq!(description(&app).as_deref(), Some("Summary:"));
            let note = &app.chat_ui.dictation.pull_request.note;
            assert!(
                note.as_ref()
                    .is_some_and(|note| note.ends_with(NOT_CREATED)),
                "{note:?}"
            );
        }
    }

    /// A pull request that exists closes the same dialog opened again, unless
    /// more is being said into it.
    #[test]
    fn a_created_pull_request_leaves_a_dialog_being_dictated_into() {
        let mut app = describing();
        drop(app.pull_request_dictation_discard());
        let dialog = app.dialogs.pull_request.clone().unwrap();
        drop(app.update(Message::SubmitPullRequest));
        assert!(app.dialogs.pull_request.is_none());
        app.dialogs.pull_request = Some(dialog.clone());
        listen_in_dialog(&mut app, SESSION + 1);
        let key = crate::github::PullRequestKey::new(dialog.repository.clone(), 1).unwrap();
        let created = crate::app::tests::pull_request_completion(
            &app,
            &dialog,
            Ok(crate::github::PullRequestCreationOutcome::Created {
                key,
                url: url::Url::parse("https://github.com/owner/repo/pull/1").unwrap(),
                pull_request: None,
                normalization_warning: None,
            }),
        );
        drop(app.update(created));
        assert_eq!(app.chat_ui.dictation.active, Some(SESSION + 1));
        assert_eq!(description(&app).as_deref(), Some("Summary:"));
    }
}
