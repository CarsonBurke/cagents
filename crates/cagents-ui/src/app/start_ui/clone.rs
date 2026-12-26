//! Cloning a repository from the page, for someone who has its address and no
//! folder yet. Git runs in a terminal of its own (see
//! [`crate::clone_recipe`]). One that worked opens as a project for a reader
//! still looking at it; for anyone else its terminal offers that.
//!
//! A clone is known by what its terminal runs, so one is answered the same
//! way when it is tried again, or ends after cagents was restarted.

use super::*;
use crate::clone_recipe::{self, Source};

mod kept;

const OPEN_ID: &str = "start.clone-open";
const ADDRESS_ID: &str = "start.clone-address";

#[derive(Debug, Clone)]
pub enum Action {
    Open,
    Cancel,
    Address(Typed),
    ChooseFolder,
    FolderChosen(Result<Option<PathBuf>, String>),
    Submit,
    /// The clone in this pane worked, just now.
    Worked(CardId),
    OpenProject(CardId),
}

impl Action {
    pub(super) fn is_from_reader(&self) -> bool {
        !matches!(self, Self::FolderChosen(_) | Self::Worked(_))
    }
}

/// What is in the address field, which can hold a password until it is
/// refused, so it is never printed.
#[derive(Clone, Default)]
pub struct Typed(pub(super) String);

impl std::fmt::Debug for Typed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Typed").finish_non_exhaustive()
    }
}

/// The form under the page's buttons. It stays while its clone runs, so the
/// address is still there after one that failed.
#[derive(Debug)]
pub(super) struct Form {
    address: Typed,
    /// It may have held a password since it was last empty, and what is left
    /// of one can look like an address.
    held_secret: bool,
    /// The folder the new one goes in.
    parent: PathBuf,
    error: Option<&'static str>,
}

/// How a clone's terminal ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum CloneEnd {
    Cloned,
    /// The repository is in its folder, and the terminal says something about
    /// it to read first.
    LookFirst,
    Failed,
}

/// Where the clone that ran as `session` went and how it ended, or `None` for
/// a terminal that ran anything else or hasn't ended.
pub(in crate::app) fn clone_end(session: &TerminalSession) -> Option<(&Path, CloneEnd)> {
    let folder = clone_recipe::folder(&session.launch)?;
    let exit = match &session.continuity {
        TerminalContinuity::RelaunchAvailable {
            last_exit: Some(exit),
            ..
        }
        | TerminalContinuity::Exited { last_exit: exit } => exit,
        _ => return None,
    };
    let end = match (exit.code, &exit.signal) {
        (Some(0), None) => CloneEnd::Cloned,
        (Some(clone_recipe::LOOK_FIRST), None) => CloneEnd::LookFirst,
        _ => CloneEnd::Failed,
    };
    Some((folder, end))
}

/// What a clone into `folder` is called.
pub(in crate::app) fn clone_name(folder: &Path) -> Cow<'_, str> {
    folder.file_name().map_or(
        Cow::Borrowed("The repository"),
        std::ffi::OsStr::to_string_lossy,
    )
}

fn send(action: Action) -> Message {
    Message::Start(super::Action::Clone(action))
}

impl Cagents {
    pub(super) fn update_clone(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Open => {
                // The folder it offers, and the picker, are this computer's.
                if crate::device::is_remote() {
                    return Task::none();
                }
                if self.start_ui.clone.is_none() {
                    let parent = self
                        .folder_beside_projects()
                        .or_else(|| {
                            directories::UserDirs::new().map(|dirs| dirs.home_dir().to_owned())
                        })
                        .unwrap_or_else(|| STARTING_DIRECTORY.clone());
                    self.start_ui.clone = Some(Form {
                        address: Typed::default(),
                        held_secret: false,
                        parent,
                        error: None,
                    });
                }
                widget::text_input::focus(widget::Id::new(ADDRESS_ID))
            }
            Action::Cancel => {
                self.start_ui.clone = None;
                crate::ui_controls::return_focus(widget::Id::new(OPEN_ID)).map(cosmic::Action::App)
            }
            Action::Address(address) => {
                if let Some(form) = &mut self.start_ui.clone {
                    form.held_secret = !address.0.is_empty()
                        && (form.held_secret || clone_recipe::may_hold_secret(&address.0));
                    form.address = address;
                    form.error = None;
                }
                Task::none()
            }
            Action::ChooseFolder => {
                let Some(form) = &self.start_ui.clone else {
                    return Task::none();
                };
                let start = form.parent.clone();
                cosmic::task::future(async move {
                    let chosen =
                        project_ui::pick_folder("Choose where to clone", Some(start)).await;
                    send(Action::FolderChosen(chosen))
                })
            }
            Action::FolderChosen(chosen) => {
                match (chosen, &mut self.start_ui.clone) {
                    (Ok(Some(parent)), Some(form)) => form.parent = parent,
                    (Err(error), _) => {
                        self.status = Some(TransientNotice::failure(
                            Raised::Asked,
                            "Couldn't choose a folder.",
                            error,
                        ));
                    }
                    (Ok(_), _) => {}
                }
                Task::none()
            }
            Action::Submit => self.start_clone(),
            Action::Worked(card) => {
                if self.remembered_focus() == Some(card) && !self.workspace_inputs_blocked() {
                    self.open_clone(card)
                } else {
                    Task::none()
                }
            }
            Action::OpenProject(card) => self.open_clone(card),
        }
    }

    fn start_clone(&mut self) -> Task<Message> {
        let Some(form) = &mut self.start_ui.clone else {
            return Task::none();
        };
        let source = match Source::parse(&form.address.0) {
            Ok(source) => source,
            Err(error) => {
                form.error = Some(error);
                return Task::none();
            }
        };
        let folder = form.parent.join(source.name());
        let title = format!("Clone {}", source.name());
        let title = normalize_card_name(&title).unwrap_or(title);
        folder
            .to_str()
            // A saved terminal holds only text.
            .ok_or_else(|| "The folder's name isn't readable text. Choose another.".to_owned())
            .and_then(|folder| {
                self.open_script_terminal(title, |shell| {
                    clone_recipe::recipe(&source, folder, shell)
                })
            })
            .unwrap_or_else(|error| {
                self.status = Some(TransientNotice::failure(
                    Raised::Asked,
                    format!("Couldn't clone {}.", source.name()),
                    error,
                ));
                Task::none()
            })
    }

    /// Opens what the ended clone in `card` cloned as a project.
    pub(in crate::app) fn open_clone(&mut self, card: CardId) -> Task<Message> {
        let Some((folder, end)) = self
            .ended_terminal(card)
            .and_then(clone_end)
            .map(|(folder, end)| (folder.to_owned(), end))
            .filter(|(_, end)| *end != CloneEnd::Failed)
        else {
            return Task::none();
        };
        // Opening a folder for anything else forgets a chat waiting for one.
        self.chat_ui.awaiting_folder = None;
        self.start_ui.clone = None;
        // It is no longer to be opened from its tab.
        self.resolve_notice(NoticeKey::Terminal(card, TerminalTopic::Runtime));
        // One to look at first keeps its pane, which says why.
        self.start_ui.opened_clone = (end == CloneEnd::Cloned).then_some(card);
        self.repository_load_task(folder, None, true)
    }

    pub(in crate::app) fn card_clones(&self, card: CardId) -> bool {
        matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(session)) if clone_recipe::folder(&session.launch).is_some()
        )
    }

    /// Answers the end of the clone in `card`, where that is news. In view,
    /// its footer says how it went and what to do next.
    pub(in crate::app) fn clone_ended(&mut self, card: CardId) {
        let Some((name, end)) = self
            .ended_terminal(card)
            .and_then(clone_end)
            .map(|(folder, end)| (clone_name(folder).into_owned(), end))
        else {
            return;
        };
        if end == CloneEnd::Cloned {
            self.start_ui.cloned = Some(card);
        }
        if self.workspace.visibility(card) != Some(VisibilityClass::Visible) {
            self.status = Some(terminal_notices::clone_notice(card, &name, end));
        }
    }

    /// Closes the pane of a clone that worked once its project shows instead.
    /// Until then the pane stays, as it does where the project can't open.
    pub(super) fn tidy_opened_clone(&mut self) -> Option<Task<Message>> {
        let card = self.start_ui.opened_clone?;
        if self
            .card_state(card)
            .is_none_or(|state| !state.existence.is_open())
        {
            self.start_ui.opened_clone = None;
            return None;
        }
        let project_shows = (self.active_workspace.is_some()
            || self.durable.active_channel.is_some())
            && !self.workspace.order().any(|shown| shown == card);
        if !project_shows || self.tidying_waits(card) {
            return None;
        }
        self.start_ui.opened_clone = None;
        Some(self.tidy_ended_terminal(card))
    }

    /// `open_folder`, the page's button for a folder already there, with the
    /// one for a repository that isn't, and its form while that is open.
    pub(super) fn with_clone<'a>(
        &'a self,
        open_folder: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let buttons = widget::row::with_children(vec![
            open_folder,
            button::secondary("Clone a repository…")
                .icon(Icon::Download)
                .id(widget::Id::new(OPEN_ID))
                .on_press(send(Action::Open))
                .into(),
        ])
        .spacing(space::S)
        .wrap();
        let mut content: Vec<Element<'a, Message>> = vec![buttons.into()];
        content.extend(self.start_ui.clone.as_ref().map(form));
        widget::column::with_children(content)
            .spacing(space::M)
            .width(Length::Fill)
            .into()
    }
}

fn form(form: &Form) -> Element<'_, Message> {
    let address = form.address.0.as_str();
    let mut field = crate::ui_controls::field::text("https://github.com/owner/repository", address)
        .name("Repository address")
        .id(widget::Id::new(ADDRESS_ID))
        .on_input(|value| send(Action::Address(Typed(value))))
        .on_submit(|_| send(Action::Submit))
        .width(Length::Fill);
    let under = match form.error {
        Some(error) => {
            field = field.error(error);
            design::caption(error).class(cosmic::theme::Text::Custom(design::destructive_text))
        }
        None => {
            let place = match Source::parse(address) {
                Ok(source) => display_path(&form.parent.join(source.name())).into_owned(),
                Err(_) => format!("a new folder in {}", display_path(&form.parent)),
            };
            design::caption(format!("Clones into {place}"))
                .class(cosmic::theme::Text::Custom(design::muted_text))
        }
    };
    widget::column::with_children(vec![
        widget::row::with_children(vec![
            crate::interaction::focused_key(field, |event| {
                matches!(
                    event,
                    iced::keyboard::Event::KeyPressed {
                        key: iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape),
                        modifiers,
                        repeat: false,
                        ..
                    } if modifiers
                        .difference(iced::keyboard::Modifiers::CAPS_LOCK)
                        .is_empty()
                )
                .then(|| send(Action::Cancel))
            }),
            button::primary("Clone")
                .on_press_maybe((!address.trim().is_empty()).then(|| send(Action::Submit)))
                .into(),
            button::secondary("Cancel")
                .on_press(send(Action::Cancel))
                .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into(),
        widget::row::with_children(vec![
            under
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into(),
            button::quiet("Change…")
                .name("Change where it goes")
                .on_press(send(Action::ChooseFolder))
                .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into(),
    ])
    .spacing(space::XS)
    .width(Length::Fill)
    .into()
}
