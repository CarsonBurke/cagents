//! Installing a provider's CLI from this window, in a terminal that shows
//! what runs. Once it ends, the CLI is looked for: found, the terminal's tab
//! closes for a reader still looking at it, back to where they pressed
//! Install; missing, the tab stays, as the installer's own words say why.
use super::*;
use crate::account::install;

/// What became of an install's terminal, for the tab that still shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum InstallEnd {
    /// The CLI is being looked for.
    Looking,
    Installed,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Running,
    /// It ended, and the CLI is being looked for.
    Looking,
    /// It ended and the CLI was looked for.
    Looked,
}

#[derive(Debug)]
pub(super) struct Install {
    provider: Provider,
    card: CardId,
    step: Step,
}

impl State {
    /// Whether an install started here still has its tab open.
    pub(in crate::app) fn has_installs(&self) -> bool {
        !self.installs.is_empty()
    }

    /// Whether `provider` is being installed, or looked for after that.
    pub(in crate::app) fn installing(&self, provider: Provider) -> bool {
        self.installs
            .iter()
            .any(|install| install.provider == provider && install.step != Step::Looked)
    }
}

impl Cagents {
    /// Installs `provider` with its maker's own command, on the computer this
    /// window's conversations run on.
    pub(super) fn install_agent(&mut self, provider: Provider) -> Task<Message> {
        self.close_account_popover();
        self.account_ui.table.close_popups();
        if self.account_ui.installing(provider) {
            return Task::none();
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
        let terminal = session.id;
        let title = format!("Install {}", install::name(provider));
        let task = self.insert_filed_terminal_card(session, None, None, Some(title));
        // A window that can't save its panes opens none, and has said so.
        let card = self.durable.cards.iter().find(
            |card| matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal),
        );
        if let Some(card) = card.map(|card| card.id) {
            self.account_ui.installs.push(Install {
                provider,
                card,
                step: Step::Running,
            });
        }
        task
    }

    /// Runs the install in `card`'s ended terminal again, and follows it also
    /// where another run of cagents started it.
    pub(in crate::app) fn install_again(&mut self, card: CardId) -> Task<Message> {
        let provider = self
            .ended_terminal(card)
            .and_then(|session| install::installs(&session.launch));
        if let Some(provider) = provider
            && !self
                .account_ui
                .installs
                .iter()
                .any(|install| install.card == card)
        {
            self.account_ui.installs.push(Install {
                provider,
                card,
                step: Step::Running,
            });
        }
        self.retry_card(card)
    }

    /// Follows the installs started here, at the end of an update.
    pub(in crate::app) fn sync_installs(&mut self) -> Task<Message> {
        if self.account_ui.installs.is_empty() {
            return Task::none();
        }
        let looking = self.account_ui.discovery_running;
        let mut look = false;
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
                look |= install.step == Step::Running;
                return false;
            };
            if !terminal_ended(session) {
                // Also where it was started over.
                install.step = if self
                    .cards
                    .get(&install.card)
                    .is_some_and(|runtime| matches!(runtime, CardRuntime::Failed(_)))
                {
                    Step::Looked
                } else {
                    Step::Running
                };
                return true;
            }
            match install.step {
                Step::Running => {
                    install.step = Step::Looking;
                    look = true;
                }
                Step::Looking if !looking => {
                    install.step = Step::Looked;
                    if self.account_ui.cli_installed(install.provider) == Some(true) {
                        tasks.push(cosmic::task::message(Message::AccountUi(
                            Action::Installed(install.card),
                        )));
                    }
                }
                Step::Looking | Step::Looked => {}
            }
            true
        });
        self.account_ui.installs = installs;
        if look {
            // A look under way may have passed before the install was done;
            // this one's answer counts instead.
            self.account_ui.look_again();
            tasks.push(self.locate_accounts());
        }
        Task::batch(tasks)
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
        let looking = self
            .account_ui
            .installs
            .iter()
            .any(|install| install.card == card && install.step != Step::Looked);
        let end = if looking {
            InstallEnd::Looking
        } else if self.account_ui.cli_installed(provider) == Some(true) {
            InstallEnd::Installed
        } else {
            InstallEnd::Missing
        };
        Some((provider, end))
    }
}
