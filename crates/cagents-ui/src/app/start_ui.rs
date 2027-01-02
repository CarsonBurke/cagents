//! What the workspace shows with no pane open: what the app is for and the
//! two steps to a first conversation, a device's name and what was saved on
//! it, or the project that is open and what can start there.
//!
//! The page only reads what the window already knows. An agent's state comes
//! from Accounts (see [`Readiness`]), whose checks run while the page lists
//! the agents, and the conversations come from the reader the Resume picker
//! uses. Nothing here writes saved browser, pane or project state.

use std::path::PathBuf;

use super::account_ui::Readiness;
use super::*;
use crate::account::{Account, AccountId, install};
use crate::agent::Provider;
use crate::ui_controls::{FadeText, button};

pub(super) mod clone;

/// The widest the page's one column grows, so its lines stay easy to read.
const COLUMN_WIDTH: f32 = 600.0;
/// How many saved conversations the page lists before "Show all".
pub(super) const LATEST: usize = 3;
/// How many projects the page offers before pointing at the sidebar.
const PROJECTS: usize = 5;
/// The column of agents' names, so their states line up.
const NAME_WIDTH: f32 = 128.0;
const OPEN_FOLDER_ID: &str = "start.open-folder";
const NEW_CHAT_ID: &str = "empty.new-chat";
/// What [`Message::NewBrowser`] is called: only Linux has browser panes.
pub(super) const NEW_BROWSER: &str = if cfg!(target_os = "linux") {
    "New browser"
} else {
    "Open in system browser"
};
/// How long an agent's button rests once a check the person asked for gives
/// it something else to do, so a second press of "Check again" starts nothing.
#[cfg(not(test))]
const ANSWER_REST: Duration = Duration::from_millis(500);
#[cfg(test)]
const ANSWER_REST: Duration = Duration::from_secs(60);

/// What the empty workspace is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    /// The projects are still being read.
    Loading,
    /// This computer has no project yet.
    First,
    /// Another device has no project yet.
    Device,
    /// There are projects, and none is chosen.
    Choose,
    /// A project or channel is chosen, with nothing open in it.
    Scoped,
}

#[derive(Debug, Default)]
pub(super) struct State {
    /// Whether the projects were read once. Opening the first folder reads
    /// them again, and the page stays up while it does.
    projects_read: bool,
    /// Whether the page listed the agents when the last update ended.
    lists_agents: bool,
    signing_in: Option<SigningIn>,
    /// The folder a conversation is to open in once an agent is ready.
    waiting_in: Option<PathBuf>,
    clone: Option<clone::Form>,
    /// The clone that this update learned has worked.
    cloned: Option<CardId>,
    /// The clone whose project is opening, and whose pane closes after it.
    opened_clone: Option<CardId>,
    /// The agent the person last asked to have checked again. How that stands
    /// is said while the page is there, and its button stays while the check
    /// runs.
    checked_again: Option<CheckedAgain>,
}

#[derive(Debug, Clone, Copy)]
struct CheckedAgain {
    provider: Provider,
    /// How it stood when the last update ended.
    readiness: Readiness,
    /// Until when its button starts nothing (see [`ANSWER_REST`]).
    rests_until: Instant,
}

impl CheckedAgain {
    fn new(provider: Provider, readiness: Readiness) -> Self {
        Self {
            provider,
            readiness,
            rests_until: Instant::now() + ANSWER_REST,
        }
    }
}

/// A sign-in started from the page. Its terminal takes the page's place, and
/// closes once the sign-in works (see [`Cagents::sign_in_worked`]), which
/// brings the person back.
#[derive(Debug)]
struct SigningIn {
    account: AccountId,
    terminal: Option<TerminalId>,
}

impl State {
    /// The page as it is once it has been in view, when an update no longer
    /// has it look at the agents for the first time.
    #[cfg(test)]
    pub(super) fn seen() -> Self {
        Self {
            lists_agents: true,
            ..Self::default()
        }
    }

    /// Whether the person last asked to have `provider` checked again.
    fn asked_about(&self, provider: Provider) -> bool {
        self.checked_again
            .is_some_and(|checked| checked.provider == provider)
    }

    /// Whether the button of `provider` changed too short a time ago for a
    /// press to be meant for what it does now.
    fn button_rests(&self, provider: Provider) -> bool {
        self.checked_again.is_some_and(|checked| {
            checked.provider == provider && Instant::now() < checked.rests_until
        })
    }

    /// Whether the form that asks what to clone is open.
    pub(super) fn asks_what_to_clone(&self) -> bool {
        self.clone.is_some()
    }

    /// Whether the sign-in that runs in `terminal` was started here.
    pub(super) fn signs_in_through(&self, terminal: TerminalId) -> bool {
        self.signing_in
            .as_ref()
            .is_some_and(|signing_in| signing_in.terminal == Some(terminal))
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    SignIn {
        provider: Provider,
        account: AccountId,
    },
    Install(Provider),
    /// Asks an agent again, or looks for the agents again where no account
    /// is known. `provider` is the one whose button was pressed here.
    CheckAgain {
        provider: Option<Provider>,
        account: Option<AccountId>,
    },
    /// The agents came into view.
    AgentsShown,
    /// An agent became ready in a project that waited for one.
    AgentReady,
    /// Every agent turned out to need installing or signing in to, after a
    /// conversation had opened by itself.
    NoAgentUsable,
    /// Expands the collapsed projects sidebar from the project chooser.
    ShowSidebar,
    Clone(clone::Action),
}

impl Action {
    pub(super) fn is_from_reader(&self) -> bool {
        match self {
            Self::SignIn { .. }
            | Self::Install(_)
            | Self::CheckAgain { .. }
            | Self::ShowSidebar => true,
            Self::AgentsShown | Self::AgentReady | Self::NoAgentUsable => false,
            Self::Clone(action) => action.is_from_reader(),
        }
    }
}

impl Cagents {
    /// What the workspace shows in place of panes, while it holds none.
    pub(super) fn start_page(&self) -> Option<Page> {
        // A pane out of sight while its close is decided is not one the
        // reader has: hiding the last one shows this page.
        if self.slots_shown() || self.workspace.shown().next().is_some() {
            return None;
        }
        Some(if self.shown_bot_place().is_some() {
            // Its bot's page is on its way.
            Page::Loading
        } else if self.active_workspace.is_some() || self.durable.active_channel.is_some() {
            Page::Scoped
        } else if self.sidebar_model.has_project_rows() {
            Page::Choose
        } else if (self.sidebar_model.data_state == sidebar::SidebarDataState::Loading
            && !self.start_ui.projects_read)
            || self.awaits_device()
        {
            Page::Loading
        } else if crate::device::is_remote() {
            Page::Device
        } else {
            Page::First
        })
    }

    /// Whether the window's device has yet to answer. Its projects come with
    /// its first answer.
    fn awaits_device(&self) -> bool {
        crate::device::is_remote() && self.shared_registry_connecting()
    }

    /// Whether the open project has nothing that could answer a new
    /// conversation, so the page is about getting an agent ready.
    fn start_page_needs_agent(&self) -> bool {
        self.start_page() == Some(Page::Scoped)
            && (self.start_ui.waiting_in.is_some() || self.no_agent_usable())
    }

    /// Whether the page lists the agents, which are then kept checked.
    pub(super) fn start_page_lists_agents(&self) -> bool {
        matches!(self.start_page(), Some(Page::First | Page::Device))
            || self.start_page_needs_agent()
    }

    /// Whether the page shows an agent being checked.
    pub(super) fn start_page_checking(&self) -> bool {
        self.start_page_lists_agents()
            && self
                .start_page_agents()
                .iter()
                .any(|(_, readiness)| *readiness == Readiness::Checking)
    }

    /// The agents the person uses and how each stands, the installed first.
    fn start_page_agents(&self) -> Vec<(Provider, Readiness)> {
        let mut agents: Vec<_> = Account::REPORTED
            .into_iter()
            .filter(|provider| self.account_ui.uses(*provider))
            .map(|provider| (provider, self.account_ui.readiness(provider)))
            .collect();
        agents.sort_by_key(|(_, readiness)| *readiness == Readiness::Missing);
        agents
    }

    /// The agent most likely to be wanted where none is ready: one that only
    /// needs signing in to, before one that needs installing. One that was
    /// signed in here before comes first.
    fn agent_to_fix(&self) -> Option<Provider> {
        std::iter::once(Provider::Codex)
            .chain(Account::REPORTED)
            .filter(|provider| provider.has_native_chat() && self.account_ui.uses(*provider))
            .filter_map(|provider| {
                let order = match self.account_ui.readiness(provider) {
                    Readiness::SignedOut { again: true } => 0,
                    Readiness::SignedOut { again: false } => 1,
                    Readiness::Missing => 2,
                    _ => return None,
                };
                Some((order, provider))
            })
            .min_by_key(|(order, _)| *order)
            .map(|(_, provider)| provider)
    }

    /// Whether an agent is known to be ready for a conversation.
    fn agent_ready(&self) -> bool {
        Provider::ALL
            .into_iter()
            .filter(|provider| provider.has_native_chat() && self.account_ui.uses(*provider))
            .any(|provider| self.account_ui.readiness(provider).is_ready())
    }

    pub(super) fn update_start(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::SignIn { provider, .. } | Action::Install(provider)
                if self.start_ui.button_rests(provider) =>
            {
                Task::none()
            }
            Action::Install(provider) => {
                self.update_account_ui(account_ui::Action::Install(provider))
            }
            Action::SignIn { account, .. } => {
                self.start_ui.signing_in = Some(SigningIn {
                    account: account.clone(),
                    terminal: None,
                });
                self.update_account_ui(account_ui::Action::SignIn(account))
            }
            Action::CheckAgain { provider, account } => {
                self.start_ui.checked_again = provider.map(|provider| {
                    CheckedAgain::new(provider, self.account_ui.readiness(provider))
                });
                self.account_ui.look_again();
                match account {
                    Some(account) => self.update_account_ui(account_ui::Action::Refresh(account)),
                    None => self.locate_accounts(),
                }
            }
            Action::AgentsShown => {
                self.start_ui.checked_again = None;
                self.account_ui.look_again();
                self.accounts_pane_shown_again()
            }
            Action::AgentReady => {
                if self.start_page() == Some(Page::Scoped) {
                    self.ensure_default_pane()
                } else {
                    Task::none()
                }
            }
            Action::NoAgentUsable => {
                let Some(card) = self.default_chat_without_agent() else {
                    return Task::none();
                };
                let _ = self.discard_unused_default_chats();
                let removed = self.workspace.remove_cards(&HashSet::from([card]));
                self.apply_viewport(removed, true, DurableChange::None)
            }
            Action::ShowSidebar => {
                if !self.chrome_ui.projects_collapsed {
                    return Task::none();
                }
                self.set_projects_collapsed(false);
                let save = self.save_settings_task(false);
                let focus = if sidebar::search_is_reachable(
                    &self.sidebar_model,
                    self.projects_sidebar_mode(),
                ) {
                    self.dispatch(Message::FocusProjectSearch)
                } else {
                    Task::none()
                };
                Task::batch([save, focus])
            }
            Action::Clone(action) => self.update_clone(action),
        }
    }

    /// The conversation that opened by itself and holds nothing yet, alone
    /// in its project, where no agent could answer it. It was opened before
    /// that was known, and hides the page that says how to put it right.
    fn default_chat_without_agent(&self) -> Option<CardId> {
        if self.slots_shown() || self.modal_is_open() {
            return None;
        }
        let mut panes = self.workspace.order();
        let card = panes.next().filter(|_| panes.next().is_none())?;
        (self.chat_is_unused_default(card) && self.no_agent_usable()).then_some(card)
    }

    /// Follows what this update left the page about. It runs after
    /// everything that may open or close a pane, or change the accounts, and
    /// asks for what would change those again with a message of its own.
    pub(super) fn sync_start_page(&mut self) -> Task<Message> {
        if self.sidebar_model.data_state != sidebar::SidebarDataState::Loading {
            self.start_ui.projects_read = true;
        }
        let page = self.start_page();
        let mut tasks = Vec::new();
        self.follow_check_again(page);
        self.follow_sign_in();
        tasks.extend(self.follow_agent_wait(page));
        if self.default_chat_without_agent().is_some() {
            tasks.push(cosmic::task::message(Message::Start(Action::NoAgentUsable)));
        }
        if let Some(card) = self.start_ui.cloned.take() {
            tasks.push(cosmic::task::message(Message::Start(Action::Clone(
                clone::Action::Worked(card),
            ))));
        }
        tasks.extend(self.tidy_opened_clone());
        let lists_agents = self.start_page_lists_agents();
        if lists_agents && !self.start_ui.lists_agents {
            tasks.push(cosmic::task::message(Message::Start(Action::AgentsShown)));
        }
        self.start_ui.lists_agents = lists_agents;
        self.sidebar_model.awaiting_device = self.awaits_device();
        // The page has the button that opens a first folder.
        self.sidebar_model.beside_start_page = matches!(page, Some(Page::First | Page::Device));
        // Until the accounts are read, a conversation's own is not known.
        let conversations = self.account_ui.registry_ready
            && matches!(page, Some(Page::First | Page::Device | Page::Choose));
        tasks.push(self.sync_start_page_conversations(conversations));
        Task::batch(tasks)
    }

    /// Follows how the agent checked again stands, for as long as the page is
    /// there to say it.
    fn follow_check_again(&mut self, page: Option<Page>) {
        self.start_ui.checked_again =
            self.start_ui
                .checked_again
                .filter(|_| page.is_some())
                .map(|checked| {
                    let readiness = self.account_ui.readiness(checked.provider);
                    if readiness == checked.readiness {
                        checked
                    } else {
                        CheckedAgain::new(checked.provider, readiness)
                    }
                });
    }

    /// Follows the sign-in started here until its terminal closes. One that
    /// failed is no longer followed, and stays, as its terminal says why.
    fn follow_sign_in(&mut self) {
        let Some(signing_in) = self.start_ui.signing_in.as_mut() else {
            return;
        };
        if signing_in.terminal.is_none() {
            signing_in.terminal = self.account_ui.sign_in_terminal_of(&signing_in.account);
        }
        let followed = match signing_in.terminal {
            None => {
                let account = signing_in.account.clone();
                self.signing_in(&account)
            }
            Some(terminal) => self.durable.cards.iter().any(|card| match &card.kind {
                CardKind::Terminal(session) => {
                    session.id == terminal
                        && card.existence.is_open()
                        && !matches!(
                            self.sign_in_end(card.id, session),
                            Some(
                                account_ui::SignInEnd::Unfinished
                                    | account_ui::SignInEnd::Settled { .. }
                            )
                        )
                }
                _ => false,
            }),
        };
        if !followed {
            self.start_ui.signing_in = None;
        }
    }

    /// Opens the conversation a project waited for, once an agent is ready
    /// and nothing else was opened there instead.
    fn follow_agent_wait(&mut self, page: Option<Page>) -> Option<Task<Message>> {
        if page != Some(Page::Scoped) {
            // A sign-in started here is still part of the wait, as an install is.
            if self.start_ui.signing_in.is_none()
                && !self.an_install_is_part_of_the_wait()
                && self.start_ui.waiting_in.is_some()
            {
                self.start_ui.waiting_in = None;
            }
            return None;
        }
        if self.no_agent_usable() {
            if self.start_ui.waiting_in != self.active_workspace {
                self.start_ui.waiting_in = self.active_workspace.clone();
            }
            return None;
        }
        let waiting_in = self.start_ui.waiting_in.as_ref()?;
        if Some(waiting_in) != self.active_workspace.as_ref() {
            self.start_ui.waiting_in = None;
            return None;
        }
        // The sign-in's own pane may still be going.
        if !self.agent_ready() || self.modal_is_open() || self.workspace.order().next().is_some() {
            return None;
        }
        self.start_ui.waiting_in = None;
        let pane = if self.durable.active_channel.is_some() {
            self.settings.default_channel_pane
        } else {
            self.settings.default_worktree_pane
        };
        (pane == crate::settings::DefaultPane::NativeChat)
            .then(|| cosmic::task::message(Message::Start(Action::AgentReady)))
    }

    pub(super) fn start_page_view(&self, page: Page) -> Element<'_, Message> {
        let content = match page {
            Page::Loading => self.loading_content(),
            Page::First => self.first_content(),
            Page::Device => self.device_content(),
            Page::Choose => self.choose_content(),
            Page::Scoped => self.scoped_content(),
        };
        let column = widget::column::with_children(content)
            .spacing(space::XL)
            .width(Length::Fill)
            .max_width(COLUMN_WIDTH);
        let view = widget::scrollable(
            widget::container(column)
                .center_x(Length::Fill)
                .padding(design::with_vertical_rail([space::XXL, space::XL].into())),
        )
        .id(widget::Id::new("start-page"))
        .direction(iced::widget::scrollable::Direction::Vertical(
            design::scrollbar(),
        ))
        .width(Length::Fill)
        .height(Length::Fill);
        // It stands apart from the list, which goes with the first agent that
        // is ready and would take that word with it unheard.
        let said = self.start_ui.checked_again.map(|checked| {
            format!(
                "{}: {}",
                install::name(checked.provider),
                self.account_ui.readiness(checked.provider).label()
            )
        });
        let view = widget::column::with_children(vec![
            crate::interaction::said(widget::Id::new("start.agent.said"), said),
            view.into(),
        ])
        .width(Length::Fill)
        .height(Length::Fill);
        // An agent's button goes once the agent is ready, and the whole list
        // with the first that is. What the page leads with is next then.
        crate::interaction::region_focus_fallback(
            view,
            if self.start_page_lists_agents() {
                crate::interaction::Watch::Leaving
            } else {
                crate::interaction::Watch::Off
            },
            widget::Id::new(match page {
                Page::Scoped => NEW_CHAT_ID,
                Page::First if self.start_page_layout_unread() => "start.reopen-window",
                _ => OPEN_FOLDER_ID,
            }),
        )
    }

    fn start_page_layout_unread(&self) -> bool {
        self.session.is_none()
            && self
                .save_health
                .as_ref()
                .is_some_and(SaveHealthState::writer_is_unavailable)
    }

    /// This computer's projects are read in a moment, so nothing is said
    /// that would only flash by. Another device can take longer.
    fn loading_content(&self) -> Vec<Element<'_, Message>> {
        if !crate::device::is_remote() {
            return Vec::new();
        }
        let device = project_ui::device_label();
        vec![introduction(
            device,
            format!("Loading the projects on {device}…"),
        )]
    }

    fn first_content(&self) -> Vec<Element<'_, Message>> {
        // Saving can also stop later, in a window whose layout was read.
        let unread = self.start_page_layout_unread();
        let reopening = self.is_reopening_window();
        let lead = if unread {
            widget::column::with_children(vec![
                introduction(
                    "This window’s saved layout couldn’t be opened",
                    format!(
                        "Your chats are still on {}. You can open a project folder now, but this window won’t remember it.",
                        crate::device::computer()
                    ),
                ),
                button::primary("Reopen window")
                    .instead("Reopening…", reopening)
                    .id(widget::Id::new("start.reopen-window"))
                    .on_press_maybe(
                        (!reopening && !self.modal_is_open()).then_some(Message::ReopenWindow),
                    )
                    .into(),
            ])
            .spacing(space::M)
            .into()
        } else {
            introduction(
                "Put coding agents to work on your projects",
                "Run Claude Code, Codex and others side by side, and review what they change.",
            )
        };
        let open_folder_button = if unread {
            button::secondary("Open folder")
                .icon(Icon::OpenFolder)
                .id(widget::Id::new(OPEN_FOLDER_ID))
                .on_press(Message::Sidebar(SidebarAction::OpenRepositoryPicker))
                .into()
        } else {
            open_folder("Open folder")
        };
        let mut content = vec![
            lead,
            section(
                "1. Open a project folder",
                Some("Agents read and edit the files in it. A Git repository works best."),
                self.with_clone(open_folder_button),
            ),
            section(
                "2. Check your agents",
                Some("You need one that's ready. You can add others later."),
                self.agent_list(None),
            ),
        ];
        content.extend(self.conversations_section());
        content
    }

    fn device_content(&self) -> Vec<Element<'_, Message>> {
        let device = project_ui::device_label();
        let mut content = vec![
            introduction(
                device,
                format!(
                    "This window works on {device}. Agents run there, with its files and its sign-ins."
                ),
            ),
            open_folder(format!("Open folder on {device}")),
        ];
        content.extend(self.conversations_section());
        content.push(section(
            format!("Agents on {device}"),
            None,
            self.agent_list(None),
        ));
        content
    }

    fn choose_content(&self) -> Vec<Element<'_, Message>> {
        let projects = &self.sidebar_model.projects;
        let rows: Vec<Element<'_, Message>> = projects
            .iter()
            .take(PROJECTS)
            .map(|project| {
                let path = crate::ui_controls::display_path(project.folder()).into_owned();
                let text = widget::column::with_children(vec![
                    crate::ui_controls::fade_text(project.name.as_str())
                        .width(Length::Fill)
                        .into(),
                    FadeText::caption(path)
                        .edge(crate::ui_controls::FadeEdge::Start)
                        .width(Length::Fill)
                        .into(),
                ])
                .spacing(space::XXS)
                .width(Length::Fill);
                widget::button::custom(
                    widget::row::with_children(vec![
                        crate::ui_controls::icon_slot(crate::ui_controls::project_icon(
                            project.avatar.as_ref(),
                            design::ROW_ICON_SIZE,
                        )),
                        text.into(),
                    ])
                    .spacing(design::list::GAP)
                    .align_y(Alignment::Center),
                )
                .name(format!("Open {}", project.name))
                .class(sidebar::navigation_row_style(false))
                .padding([space::S, design::list::INSET])
                .width(Length::Fill)
                .on_press(Message::Sidebar(SidebarAction::OpenRepository {
                    project_id: project.id,
                    repository: project.repository.clone(),
                }))
                .into()
            })
            .collect();
        let more = projects.len() > PROJECTS || rows.is_empty();
        let sidebar_hidden = self.chrome_ui.projects_collapsed;
        let mut content = vec![introduction(
            "Choose a project",
            if more && sidebar_hidden {
                if rows.is_empty() {
                    "Open the sidebar to see your projects and start new chats."
                } else {
                    "Open the sidebar to see the rest of your projects and start new chats."
                }
            } else if more {
                "Pick one from the sidebar to see its chats and start new ones."
            } else {
                "Its chats open here, and you can start new ones."
            },
        )];
        let show_sidebar = (more && sidebar_hidden).then(|| {
            button::secondary("Show sidebar")
                .id(widget::Id::new("start.show-sidebar"))
                .on_press(Message::Start(Action::ShowSidebar))
                .into()
        });
        if !rows.is_empty() {
            if let Some(show_sidebar) = show_sidebar {
                content.push(
                    widget::column::with_children(vec![list(rows), show_sidebar])
                        .spacing(space::S)
                        .into(),
                );
            } else {
                content.push(list(rows));
            }
        } else if let Some(show_sidebar) = show_sidebar {
            content.push(show_sidebar);
        }
        let open_folder = button::secondary("Open another folder")
            .icon(Icon::OpenFolder)
            .on_press(Message::Sidebar(SidebarAction::OpenRepositoryPicker))
            .into();
        content.push(if crate::device::is_remote() {
            open_folder
        } else {
            self.with_clone(open_folder)
        });
        content.extend(self.conversations_section());
        content
    }

    fn scoped_content(&self) -> Vec<Element<'_, Message>> {
        let directory = self
            .terminal_directory()
            .unwrap_or_else(|| STARTING_DIRECTORY.clone());
        let name = self
            .durable
            .active_channel
            .and_then(|id| {
                self.durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
                    .map(|channel| channel.title.clone())
            })
            // A channel is untitled until something is said in it.
            .filter(|title| !title.trim().is_empty())
            .or_else(|| {
                directory
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| {
                if self.durable.active_channel.is_some() {
                    "New channel".into()
                } else {
                    "Project".into()
                }
            });
        let shown_dir = display_path(&directory).into_owned();
        let heading = widget::column::with_children(vec![
            design::display(name).into(),
            crate::interaction::tooltip(
                FadeText::caption(shown_dir.clone())
                    .edge(crate::ui_controls::FadeEdge::Start)
                    .width(Length::Fill),
                shown_dir,
            ),
        ])
        .spacing(space::S);
        let needs_agent = self.start_page_needs_agent();
        let mut content: Vec<Element<'_, Message>> =
            vec![heading.into(), self.scope_actions(needs_agent)];
        if needs_agent {
            let all_off = !Account::REPORTED
                .into_iter()
                .any(|provider| self.account_ui.uses(provider));
            content.push(section(
                "No agent is ready yet",
                // The list says so itself where every agent is turned off.
                (!all_off).then_some("Sign in to one, or install it, to start a chat here."),
                self.agent_list(self.agent_to_fix()),
            ));
        }
        content
    }

    /// What can start in the open project. A new conversation is what the
    /// page leads with, unless no agent could answer it yet.
    fn scope_actions(&self, needs_agent: bool) -> Element<'_, Message> {
        let quick =
            |glyph, label: &'static str, tip: crate::interaction::TipBody<'static>, id, message| {
                crate::interaction::tooltip(
                    button::secondary(label)
                        .icon(glyph)
                        .id(widget::Id::new(id))
                        .on_press(message),
                    tip,
                )
            };
        let tip = |shortcut| {
            workspace_widget::shortcut_tooltip(shortcut, &self.settings.keyboard_shortcuts)
        };
        let conversation = if needs_agent {
            button::secondary("New chat")
        } else {
            button::primary("New chat")
        };
        let mut actions: Vec<Element<'_, Message>> = vec![
            crate::interaction::tooltip(
                conversation
                    .icon(Icon::Chat)
                    .id(widget::Id::new(NEW_CHAT_ID))
                    .on_press(Message::ChromeUi(chrome_ui::Action::Launch(
                        chrome_ui::NewTab::Thread,
                    ))),
                tip(workspace_widget::GlobalShortcut::NewThread),
            ),
            quick(
                Icon::History,
                "Resume chat",
                "Open a saved chat".into(),
                "empty.resume-conversation",
                Message::ResumeConversation(resume_ui::Action::Open),
            ),
            quick(
                Icon::Terminal,
                "Terminal",
                tip(workspace_widget::GlobalShortcut::NewTerminal).into(),
                "empty.new-terminal",
                Message::NewTerminal,
            ),
        ];
        // An editor needs a worktree to open on; without one the workspace
        // offers only what can start anywhere.
        if self.editor_worktree().is_some() {
            actions.push(quick(
                Icon::TextFile,
                "Editor",
                tip(workspace_widget::GlobalShortcut::NewEditor).into(),
                "empty.new-editor",
                Message::NewEditor,
            ));
        }
        actions.push(quick(
            Icon::Browser,
            "Browser",
            if self.browser_is_external_only() {
                "Open in system browser"
            } else {
                NEW_BROWSER
            }
            .into(),
            "empty.new-browser",
            Message::NewBrowser,
        ));
        widget::row::with_children(actions)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .wrap()
            .into()
    }

    /// Every agent the person uses, how it stands and the button that gets
    /// it ready. `lead` is the one whose button the page leads with.
    fn agent_list(&self, lead: Option<Provider>) -> Element<'_, Message> {
        let agents = self.start_page_agents();
        if agents.is_empty() {
            return list(vec![
                widget::row::with_children(vec![
                    design::body("Every agent is turned off.")
                        .width(Length::Fill)
                        .into(),
                    button::secondary("Open Settings")
                        .id(widget::Id::new("start.open-accounts-settings"))
                        .on_press(Message::Palette(palette_ui::Action::OpenSettingsPage(
                            SettingsCategory::Accounts,
                        )))
                        .into(),
                ])
                .spacing(space::M)
                .padding([space::S, space::M])
                .align_y(Alignment::Center)
                .into(),
            ]);
        }
        list(
            agents
                .into_iter()
                .map(|(provider, readiness)| {
                    self.agent_row(provider, readiness, lead == Some(provider))
                })
                .collect(),
        )
    }

    fn agent_row(
        &self,
        provider: Provider,
        readiness: Readiness,
        lead: bool,
    ) -> Element<'_, Message> {
        let name = install::name(provider);
        let state = crate::ui_controls::fade_text(readiness.label())
            .width(Length::Fill)
            .class(cosmic::theme::Text::Custom(match readiness {
                Readiness::Ready | Readiness::SelfManaged | Readiness::Unreported => {
                    design::success_text
                }
                _ => design::muted_text,
            }));
        // What the last check ran into, where it left the state unknown.
        let failure = matches!(readiness, Readiness::Unconfirmed { .. })
            .then(|| self.account_ui.check_failure(provider))
            .flatten();
        let state: Element<'_, Message> = match failure {
            Some(failure) => crate::interaction::tooltip(state, failure.to_owned()),
            None => state.into(),
        };
        let mut row: Vec<Element<'_, Message>> = vec![
            crate::ui_controls::icon_slot(crate::ui_controls::passive_icon(
                crate::ui_controls::provider_icon(provider),
                design::ROW_ICON_SIZE,
            )),
            design::body(name)
                .font(design::heading_font())
                .width(Length::Fixed(NAME_WIDTH))
                .into(),
            state,
        ];
        row.extend(self.agent_remedy(provider, readiness, lead));
        let row = widget::row::with_children(row)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .height(design::HEADER_HEIGHT);
        widget::container(row)
            .padding([0.0, space::M])
            .width(Length::Fill)
            .into()
    }

    /// The button that gets an agent that isn't ready there.
    fn agent_remedy(
        &self,
        provider: Provider,
        readiness: Readiness,
        lead: bool,
    ) -> Option<Element<'_, Message>> {
        let name = install::name(provider);
        let account = || self.account_ui.sign_in_account(provider);
        // An agent's button goes by one name whatever it does, so the keyboard
        // stays on it when the agents change places.
        let button = |label: &'static str| {
            if lead {
                button::primary(label)
            } else {
                button::secondary(label)
            }
            .id(widget::Id::from(format!(
                "start.agent.{}",
                provider.executable()
            )))
        };
        let asked = self.start_ui.asked_about(provider);
        let check_again = |checking| {
            button("Check again")
                .instead("Checking…", checking)
                .focus_stop(asked)
        };
        let sign_in = || -> Option<Element<'_, Message>> {
            let account = account()?;
            let open = self.running_sign_in_card(&account);
            let closing = self.sign_in_closing(&account);
            let starting = open.is_none() && !closing && self.signing_in(&account);
            let press = match open {
                // It may be in another project, or in none.
                Some(card) => Some(Message::Sidebar(SidebarAction::OpenCard { card })),
                None => (!starting && !closing)
                    .then(|| Message::Start(Action::SignIn { provider, account })),
            };
            Some(
                button("Sign in")
                    .instead("Signing in…", starting)
                    .instead(account_ui::SHOW_SIGN_IN, open.is_some())
                    .name(if open.is_some() {
                        format!("{} to {name}", account_ui::SHOW_SIGN_IN)
                    } else {
                        format!("Sign in to {name}")
                    })
                    .disabled_reason(if closing {
                        "The last sign-in is still closing"
                    } else {
                        "The sign-in is starting"
                    })
                    .on_press_maybe(press)
                    .into(),
            )
        };
        Some(match readiness {
            Readiness::Ready
            | Readiness::OutOfUsage
            | Readiness::SelfManaged
            | Readiness::Unreported => return None,
            Readiness::Checking if !asked => return None,
            Readiness::Checking => check_again(true)
                .name(format!("Checking {name}"))
                .disabled_reason(format!("Waiting for {name} to answer"))
                .into(),
            Readiness::SignedOut { .. } => sign_in()?,
            // One whose first check failed may be signed out. Codex may also
            // be working on a stored API key, which its sign-in deletes as it
            // starts.
            Readiness::Unconfirmed { signed_in_at: None } if provider != Provider::Codex => {
                sign_in()?
            }
            Readiness::Unconfirmed { .. } => {
                let account = account();
                let ready = account
                    .as_ref()
                    .is_none_or(|account| self.account_ui.can_check_again(account));
                check_again(false)
                    .name(format!("Check {name} again"))
                    .disabled_reason("Checked a moment ago. Try again in a minute.")
                    .on_press_maybe(ready.then(|| {
                        Message::Start(Action::CheckAgain {
                            provider: Some(provider),
                            account,
                        })
                    }))
                    .into()
            }
            Readiness::Unknown => check_again(false)
                .name(format!("Look for {name} again"))
                .on_press(Message::Start(Action::CheckAgain {
                    provider: Some(provider),
                    account: None,
                }))
                .into(),
            Readiness::Missing => {
                let installing = self.account_ui.installing(provider);
                let button = button("Install")
                    .instead("Installing…", installing)
                    .name(if installing {
                        format!("Installing {name}, show its tab")
                    } else {
                        format!("Install {name}")
                    })
                    .on_press(Message::Start(Action::Install(provider)));
                if installing {
                    crate::interaction::tooltip(button, "Show its tab")
                } else {
                    crate::interaction::tooltip(
                        button,
                        format!("Runs {}", install::command(provider)),
                    )
                }
            }
        })
    }

    /// The latest saved conversations. This computer's appear once found,
    /// and nothing is said while there are none; another device's take
    /// longer, and are what a person often went there for.
    fn conversations_section(&self) -> Option<Element<'_, Message>> {
        let rows = self.latest_conversations(LATEST);
        let remote = crate::device::is_remote();
        if rows.is_empty() && !remote {
            return None;
        }
        let device = project_ui::device_label();
        let title = if remote {
            format!("Saved chats on {device}")
        } else {
            "Saved chats".to_owned()
        };
        let show_all = || {
            button::quiet("Show all")
                .name(title.clone())
                .on_press(Message::ResumeConversation(resume_ui::Action::Open))
        };
        let body: Element<'_, Message> = if !rows.is_empty() {
            widget::column::with_children(vec![list(rows), show_all().into()])
                .spacing(space::S)
                .into()
        } else if self.start_page_conversations_pending() {
            design::body(format!("Looking for saved chats on {device}…"))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into()
        } else if self.resume_ui.error.is_some() {
            widget::row::with_children(vec![
                design::body("Couldn't read them.")
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
                show_all().into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into()
        } else {
            design::body("None yet.")
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into()
        };
        Some(section(title.clone(), None, body))
    }
}

/// The page's title and the sentence under it.
fn introduction<'a>(
    title: impl Into<std::borrow::Cow<'a, str>> + 'a,
    detail: impl Into<std::borrow::Cow<'a, str>> + 'a,
) -> Element<'a, Message> {
    widget::column::with_children(vec![
        design::display(title).into(),
        design::body(detail)
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .into(),
    ])
    .spacing(space::S)
    .into()
}

fn section<'a>(
    title: impl Into<std::borrow::Cow<'a, str>> + 'a,
    detail: Option<&'a str>,
    body: Element<'a, Message>,
) -> Element<'a, Message> {
    let mut heading = vec![design::heading(title).into()];
    heading.extend(detail.map(|detail| {
        design::body(detail)
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .into()
    }));
    widget::column::with_children(vec![
        widget::column::with_children(heading)
            .spacing(space::XS)
            .into(),
        body,
    ])
    .spacing(space::S)
    .width(Length::Fill)
    .into()
}

fn open_folder<'a>(label: impl Into<std::borrow::Cow<'a, str>>) -> Element<'a, Message> {
    button::primary(label)
        .icon(Icon::OpenFolder)
        .id(widget::Id::new(OPEN_FOLDER_ID))
        .on_press(Message::Sidebar(SidebarAction::OpenRepositoryPicker))
        .into()
}

/// Rows on one raised surface, with a rule between them.
fn list(rows: Vec<Element<'_, Message>>) -> Element<'_, Message> {
    let mut lines = Vec::with_capacity(rows.len() * 2);
    for (index, row) in rows.into_iter().enumerate() {
        if index > 0 {
            lines.push(design::horizontal_rule());
        }
        lines.push(row);
    }
    widget::container(widget::column::with_children(lines))
        .class(design::surface(
            Some(design::raised),
            [design::RADIUS_M; 4],
            true,
        ))
        .padding(design::BORDER_WIDTH)
        .width(Length::Fill)
        .into()
}

#[cfg(test)]
#[path = "start_ui/tests.rs"]
mod tests;
