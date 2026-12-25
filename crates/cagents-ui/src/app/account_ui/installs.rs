//! Installing a provider's CLI from this window, in a terminal that shows
//! what runs. Once it ends, the CLI is looked for: found, the terminal's tab
//! closes for a reader still looking at it, back to where they pressed
//! Install; missing, the tab stays, as the installer's own words say why.
//!
//! An install is known by what its terminal runs, so one is followed the same
//! way whoever started it: this window, another, or cagents before a restart.
use super::*;
use crate::account::install;

/// What became of an install's terminal, for the tab that still shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum InstallEnd {
    /// The CLI is being looked for.
    Looking,
    Installed,
    Missing,
    /// The look for the CLI failed, so nothing is known.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Neither running nor ended, as a saved terminal nothing is connected to.
    Idle,
    Running,
    /// It ended, and the CLI is being looked for.
    Looking,
    /// It ended, and the look for the CLI failed.
    Unanswered,
    /// It ended and the CLI was looked for.
    Looked,
}

#[derive(Debug)]
pub(super) struct Install {
    provider: Provider,
    card: CardId,
    step: Step,
    /// Whether this window saw it before it ended.
    watched: bool,
}

impl State {
    /// Whether `provider` is being installed, or looked for after that.
    pub(in crate::app) fn installing(&self, provider: Provider) -> bool {
        self.installing_in(provider).is_some()
    }

    fn installing_in(&self, provider: Provider) -> Option<CardId> {
        self.installs
            .iter()
            .find(|install| {
                install.provider == provider
                    && matches!(install.step, Step::Running | Step::Looking)
            })
            .map(|install| install.card)
    }
}

impl Cagents {
    /// Installs `provider` with its maker's own command, on the computer this
    /// window's conversations run on.
    pub(super) fn install_agent(&mut self, provider: Provider) -> Task<Message> {
        self.close_account_popover();
        self.account_ui.table.close_popups();
        if let Some(card) = self.account_ui.installing_in(provider) {
            // It may be in another project than the one on screen.
            return cosmic::task::message(Message::Sidebar(SidebarAction::OpenCard { card }));
        }
        // It may have been found since the button was drawn.
        if !self.account_ui.cli_missing(provider) {
            return self.locate_accounts();
        }
        let home = if crate::device::is_remote() {
            crate::device::home().cloned()
        } else {
            std::env::var_os("HOME").map(PathBuf::from)
        };
        let shell = home
            .ok_or_else(|| "The home folder isn't known".to_owned())
            .and_then(|home| LaunchRecipe::shell(home).map_err(|error| error.to_string()));
        let mut shell = match shell {
            Ok(shell) => shell,
            Err(error) => {
                self.status = Some(TransientNotice::failure(
                    Raised::Asked,
                    format!("Couldn't install {}.", install::name(provider)),
                    error,
                ));
                return Task::none();
            }
        };
        if let Some(program) = crate::device::shell() {
            shell.program = program.to_owned();
        }
        let session = fresh_terminal_session(install::recipe(provider, shell));
        let title = format!("Install {}", install::name(provider));
        self.insert_filed_terminal_card(session, None, None, Some(title))
    }

    /// Follows the installs whose tabs are open, at the end of an update.
    pub(in crate::app) fn sync_installs(&mut self) -> Task<Message> {
        for card in &self.durable.cards {
            if let CardKind::Terminal(session) = &card.kind
                && let Some(provider) = install::installs(&session.launch)
                && card.existence.is_open()
                && !self
                    .account_ui
                    .installs
                    .iter()
                    .any(|install| install.card == card.id)
            {
                self.account_ui.installs.push(Install {
                    provider,
                    card: card.id,
                    step: Step::Idle,
                    watched: false,
                });
            }
        }
        if self.account_ui.installs.is_empty() {
            return Task::none();
        }
        let looking = self.account_ui.discovery_running;
        let mut look = false;
        let mut missed = None;
        let mut tasks = Vec::new();
        let mut installs = std::mem::take(&mut self.account_ui.installs);
        installs.retain_mut(|install| {
            let session = self
                .card_state(install.card)
                .filter(|state| state.existence.is_open())
                .and_then(|state| match &state.kind {
                    CardKind::Terminal(session) => Some(session),
                    _ => None,
                });
            let Some(session) = session else {
                // Closed before it was done, it may have been far enough.
                look |= matches!(install.step, Step::Idle | Step::Running);
                return false;
            };
            // One tried again keeps its last ending until the new terminal
            // is there.
            let starting = self.terminal_retry_pending(install.card)
                || self.terminal_start_in_flight(install.card);
            if starting || !terminal_ended(session) {
                install.watched = true;
                install.step = match self.cards.get(&install.card) {
                    _ if starting => Step::Running,
                    _ if self.saved_terminal_disconnected(install.card) => Step::Idle,
                    Some(CardRuntime::Failed(_)) => Step::Idle,
                    None if session.continuity.live_proof().is_none() => Step::Idle,
                    _ => Step::Running,
                };
                return true;
            }
            if matches!(self.cards.get(&install.card), Some(CardRuntime::Failed(_))) {
                // Trying it again didn't start; its tab says why.
                install.step = Step::Idle;
                return true;
            }
            match install.step {
                Step::Idle | Step::Running => {
                    install.step = Step::Looking;
                    // A look under way may have passed before the install was
                    // done. One that had ended before this window saw it is
                    // answered by any look.
                    look |= install.watched || !looking;
                }
                Step::Looking | Step::Unanswered
                    if !looking && !self.account_ui.installed_provisional =>
                {
                    if self.account_ui.discovery_failed {
                        install.step = Step::Unanswered;
                        return true;
                    }
                    install.step = Step::Looked;
                    if self.account_ui.cli_installed(install.provider) == Some(true) {
                        tasks.push(cosmic::task::message(Message::AccountUi(
                            Action::Installed(install.card),
                        )));
                    } else if install.watched
                        && self.workspace.visibility(install.card) != Some(VisibilityClass::Visible)
                    {
                        missed = Some((install.card, install.provider));
                    }
                }
                Step::Looking | Step::Unanswered | Step::Looked => {}
            }
            true
        });
        self.account_ui.installs = installs;
        if let Some((card, provider)) = missed {
            self.status = Some(terminal_notices::install_notice(card, provider));
        }
        if look {
            self.account_ui.look_again();
            tasks.push(self.locate_accounts());
        }
        Task::batch(tasks)
    }

    /// Whether a project that waits for an agent goes on waiting, as one is
    /// being installed or its install is what the reader looks at.
    pub(in crate::app) fn an_install_is_part_of_the_wait(&self) -> bool {
        self.account_ui.installs.iter().any(|install| {
            matches!(install.step, Step::Running | Step::Looking)
                || self.workspace.focused() == Some(install.card)
        })
    }

    /// Closes the tab of an install that worked for a reader still looking at
    /// it. One who has gone elsewhere stays there, and the tab says so.
    pub(super) fn leave_install(&mut self, card: CardId) -> Task<Message> {
        if self.remembered_focus() == Some(card) && !self.workspace_inputs_blocked() {
            self.tidy_ended_terminal(card)
        } else {
            Task::none()
        }
    }

    /// How the install that ran as `session` in `card` ended, or `None` for a
    /// terminal that ran anything else or hasn't ended.
    pub(in crate::app) fn install_end(
        &self,
        card: CardId,
        session: &TerminalSession,
    ) -> Option<(Provider, InstallEnd)> {
        let provider = install::installs(&session.launch).filter(|_| terminal_ended(session))?;
        let step = self
            .account_ui
            .installs
            .iter()
            .find(|install| install.card == card)
            .map(|install| install.step);
        let end = match step {
            Some(Step::Looked) if self.account_ui.cli_installed(provider) == Some(true) => {
                InstallEnd::Installed
            }
            Some(Step::Looked) => InstallEnd::Missing,
            Some(Step::Unanswered) if !self.account_ui.discovery_running => InstallEnd::Unknown,
            _ => InstallEnd::Looking,
        };
        Some((provider, end))
    }
}
