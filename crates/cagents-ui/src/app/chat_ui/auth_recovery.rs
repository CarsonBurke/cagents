//! Recovery belongs to the account this conversation actually launched with.
use super::*;
use crate::app::account_ui::LoginConfirmed;
use crate::chat::claude_login::ClaudeLogin;

/// What this window has done about a conversation's failed sign-in.
pub(super) struct Check {
    /// The turn it failed.
    turn: u64,
    /// The account as it was when the failure was first seen, then as it was
    /// when the provider was last asked.
    seen: LoginConfirmed,
    state: Asked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    NotYet,
    /// By this command, where the question took one.
    By(Option<u64>),
    /// And the question itself was refused.
    Refused,
}

pub(super) struct Recovery {
    pub(super) account: Account,
    label: String,
    signing_in: bool,
    /// Whether a sign-in just worked and the answer about it is on its way.
    checking: bool,
    /// Whether a sign-in just worked and the account couldn't be read since.
    unread: bool,
    login_change: Option<String>,
    /// Whether the account has been read as signed in since it failed here.
    confirmed: bool,
    /// Whether the conversation never started: there is nothing to resume,
    /// and the composer's Send starts it once the account is signed in.
    pub(super) draft: bool,
    /// The other accounts the person can continue the conversation on. It
    /// never leaves an account that is signed out by itself.
    continue_on: Option<continue_on::ContinueOn>,
}
impl Runtime {
    pub(super) fn auth_error(&self) -> Option<&str> {
        // A permanent start refusal has no typed sign-in remedy. Raw local
        // or older snapshot text is diagnostic, not authority to retry it.
        if self.start_blocked.is_some() {
            return None;
        }
        self.snapshot
            .error
            .as_deref()
            .into_iter()
            .chain(self.error.as_deref())
            .find(|error| chat::requires_sign_in(self.session.launch.provider, error))
    }
    /// Whether this agent must be updated before a sign-in can reach it.
    fn auth_needs_update(&self) -> bool {
        self.auth_error()
            .is_some_and(|error| chat::sign_in_needs_update(self.session.launch.provider, error))
    }
    fn sign_in_lapsed(&self) -> bool {
        self.auth_error()
            .is_some_and(|error| chat::sign_in_lapsed(self.session.launch.provider, error))
    }
    pub(super) fn auth_verification_detail(&self) -> Option<&str> {
        self.auth_error()
            .and_then(chat::sign_in_verification_detail)
    }
    pub(super) fn active_auth_notice(&self, anchor: &Option<String>, message: &str) -> bool {
        self.auth_error().is_some()
            && failure::same_prompt(
                self.session.launch.provider,
                anchor.as_deref(),
                self.notice_anchor(&self.snapshot, &self.turns),
            )
            && chat::requires_sign_in(self.session.launch.provider, message)
    }
    /// Whether a draft has a message to send again once signed in.
    fn has_unsent_draft(&self) -> bool {
        !self.composer.text().trim().is_empty() || !self.attachments.is_empty()
    }
    /// Whether signing in again can bring this conversation back in this
    /// pane: it is still running, reconnecting starts it again because its
    /// daemon connection is gone, or its ended actor resumes in place.
    /// A stopped conversation the daemon still holds would only attach to the
    /// same stopped view again (#4482).
    fn resumes_after_sign_in(&self) -> bool {
        !self.snapshot.exited || !self.connected() || self.resumes_in_place()
    }
    /// Whether this window asks the provider about a new sign-in, without the
    /// reader: only a running conversation, or one put away while idle, of a
    /// provider that reads its sign-in again.
    fn checks_sign_in_itself(&self) -> bool {
        matches!(
            self.session.launch.provider,
            Provider::Claude | Provider::Codex
        ) && self.connected()
            && (!self.provider_stopped()
                || self.snapshot.provider_parked && self.resumes_in_place())
    }
    /// Whether the provider is being asked if a new sign-in works, without
    /// the reader having asked.
    fn checking_sign_in(&self) -> bool {
        matches!(
            (&self.sign_in_check, self.commands.in_flight()),
            (Some(Check { state: Asked::By(Some(command)), .. }), Some(pending))
                if pending.id == *command
        )
    }
    /// Whether the agent was asked if the sign-in that this turn needs works.
    fn sign_in_was_asked_about(&self) -> bool {
        self.sign_in_check.as_ref().is_some_and(|check| {
            check.turn == self.snapshot.turn_generation && check.state != Asked::NotYet
        })
    }
    /// Whether `command`, which was refused, is a check nobody asked for.
    pub(super) fn automatic_check_refused(&mut self, command: u64) -> bool {
        self.sign_in_check
            .as_mut()
            .filter(|check| check.state == Asked::By(Some(command)))
            .map(|check| check.state = Asked::Refused)
            .is_some()
    }
    fn recovery_available(&self) -> bool {
        self.auth_error().is_some()
            && self.commands.is_idle()
            && self.queued.is_none()
            && !self.snapshot.busy
            && !self.choosing_attachments()
    }
}

/// Whether `recipe`, which binds no provider home, runs under `system_home`,
/// the HOME of the system account its window knows: it keeps HOME, or names
/// that one.
fn runs_under_system_home(
    recipe: &crate::model::LaunchRecipe,
    system_home: Option<&std::ffi::OsStr>,
) -> bool {
    !recipe.unset_environment.contains("HOME")
        && recipe.environment.get("HOME").is_none_or(|home| {
            system_home.is_some_and(|system| Path::new(home) == Path::new(system))
        })
}

impl Cagents {
    fn auth_account(&self, runtime: &Runtime) -> Option<Account> {
        let launch = &runtime.session.launch;
        let recipe = &launch.recipe;
        let variable = account::home_variable(launch.provider);
        // ProcessSpec removes explicitly unset bindings before spawning, so
        // an unset home is no home: the CLI resolves its default from HOME,
        // as the system Claude login launches it. A recipe with no bound
        // provider home must name the same HOME as this window's known
        // system account, the device's in a device window, which
        // `chat_account` then requires to resolve that default too. A
        // provider with no home variable of its own always resolves that
        // default.
        let bound = match launch.provider {
            // Antigravity names its home on the command line.
            Provider::Antigravity => {
                match crate::agent::antigravity::selected_home(&recipe.arguments) {
                    Ok(home) => home.map(|home| home.as_os_str().to_string_lossy()),
                    Err(_) => return None,
                }
            }
            _ => variable
                .filter(|variable| !recipe.unset_environment.contains(*variable))
                .and_then(|variable| recipe.environment.get(variable))
                .map(|home| std::borrow::Cow::Borrowed(home.as_str())),
        };
        match bound {
            Some(home) if home.is_empty() => return None,
            Some(_) => {}
            None => {
                // A device window's system account is the device's, under
                // the HOME its daemon reported, not this computer's.
                let system_home = if crate::device::is_remote() {
                    crate::device::home().map(|home| home.as_os_str().to_owned())
                } else {
                    std::env::var_os("HOME")
                };
                if !runs_under_system_home(recipe, system_home.as_deref()) {
                    return None;
                }
            }
        }
        let id = match variable {
            Some(_) => self.chat_account(launch.provider, recipe)?,
            None if launch.provider == Provider::Antigravity => {
                self.chat_account(launch.provider, recipe)?
            }
            // Nothing tells its logins apart, so under this window's HOME it
            // runs on its system sign-in.
            None => Account::system(launch.provider).id(),
        };
        let account = self.known_account(&id)?;
        account.resolved_home()?;
        Some(account)
    }
    pub(super) fn chat_auth_recovery(&self, runtime: &Runtime) -> Option<Recovery> {
        runtime.auth_error()?;
        let account = self.auth_account(runtime)?;
        Some(Recovery {
            label: self
                .account_label(&account.id())
                .unwrap_or_else(|| self.resume_account_label(&runtime.session)),
            confirmed: runtime.sign_in_check.as_ref().is_some_and(|check| {
                check.turn == runtime.snapshot.turn_generation
                    && (check.state == Asked::Refused
                        || check.seen.readings
                            != self.account_login_confirmed(&account.id()).readings)
            }),
            draft: runtime.is_draft(),
            continue_on: self.accounts_to_choose(runtime),
            signing_in: self.account_sign_in_running(&account),
            checking: self.account_reading_sign_in(&account) || runtime.checking_sign_in(),
            unread: self.account_sign_in_unread(&account, runtime.snapshot.finished_at),
            login_change: self.account_login_change(&account),
            account,
        })
    }
    pub(super) fn chat_auth_recovery_enabled(&self, target: Target) -> bool {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return false;
        };
        runtime.target == target
            && runtime.recovery_available()
            && !self.chat_start_pending(target.card)
            && self
                .auth_account(runtime)
                .is_some_and(|account| !self.account_sign_in_running(&account))
    }
    pub(super) fn chat_auth_resume_enabled(&self, target: Target) -> bool {
        self.chat_auth_recovery_enabled(target)
            && matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime))
                if !runtime.is_draft()
                    // The running agent is the one too old to read a new
                    // sign-in; resuming it would only fail the same way.
                    && !runtime.auth_needs_update()
                    && runtime.resumes_after_sign_in()
                    && self.auth_account(runtime).is_some_and(|account| self.account_login_change(&account).is_none()))
    }
    pub(super) fn resume_after_sign_in(&mut self, target: Target) -> Task<Message> {
        if self.chat_retry_blocked(target.card) || !self.chat_auth_resume_enabled(target) {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return Task::none();
        };
        if runtime.disconnected || runtime.snapshot.exited {
            return self.handle_chat_ui(Action::Reconnect(target));
        }
        let Some(failure) = runtime.auth_error().map(str::to_owned) else {
            return Task::none();
        };
        let Some(account) = self.auth_account(runtime) else {
            return Task::none();
        };
        let expected = self.expected_account_login(&account);
        self.chat_send(
            target,
            Command::ResumeAfterLogin { failure, expected },
            false,
        )
    }
    /// Asks each visible conversation whose sign-in failed whether it works
    /// again, once this window has read its account as signed in since: once
    /// for a failure, and once more for each sign-in after that. Nothing is
    /// sent again.
    pub(in crate::app) fn check_signed_in_chats(&mut self) -> Task<Message> {
        let failed: Vec<_> = self
            .workspace
            .mounted_visibility()
            .filter(|(_, visibility)| *visibility == VisibilityClass::Visible)
            .filter_map(|(card, _)| match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime))
                    if runtime.auth_error().is_some() && runtime.checks_sign_in_itself() =>
                {
                    let account = self.auth_account(runtime)?;
                    Some((runtime.target, self.account_login_confirmed(&account.id())))
                }
                _ => None,
            })
            .collect();
        if failed.is_empty() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        for (target, now) in failed {
            let enabled = self.chat_auth_resume_enabled(target);
            let Some(runtime) = self.chat_runtime_mut(target) else {
                continue;
            };
            let turn = runtime.snapshot.turn_generation;
            let check = match &mut runtime.sign_in_check {
                Some(check) if check.turn == turn => check,
                check => check.insert(Check {
                    turn,
                    seen: now,
                    state: Asked::NotYet,
                }),
            };
            if check.seen.readings == now.readings
                || (check.state != Asked::NotYet && check.seen.sign_ins == now.sign_ins)
                || !enabled
            {
                continue;
            }
            check.seen = now;
            let before = runtime.next_command;
            tasks.push(self.resume_after_sign_in(target));
            if let Some(runtime) = self.chat_runtime_mut(target) {
                let sent = runtime.next_command;
                if let Some(check) = &mut runtime.sign_in_check {
                    check.state = Asked::By((sent != before).then_some(sent));
                }
            }
        }
        Task::batch(tasks)
    }
    pub(super) fn sign_in_chat(&mut self, target: Target, account: Account) -> Task<Message> {
        if !self.chat_auth_recovery_enabled(target) {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return Task::none();
        };
        if self.auth_account(runtime).as_ref() != Some(&account)
            || self.known_account(&account.id()).as_ref() != Some(&account)
        {
            return Task::none();
        }
        self.sign_in_from(target.card, account.id())
    }
}

impl Recovery {
    /// Whether the sign-in worked, so nothing says any more that it expired.
    fn just_worked(&self) -> bool {
        self.checking && self.login_change.is_none()
    }

    /// Whether the chat is on its way to another account, where it needs no
    /// sign-in to this one.
    fn is_going(&self) -> bool {
        self.continue_on
            .as_ref()
            .is_some_and(continue_on::ContinueOn::is_going)
    }

    /// Whether the sign-in worked, but nothing has said that the account can
    /// be used again. Only the chat itself can, so trying it is the way on.
    fn is_untried(&self, runtime: &Runtime) -> bool {
        self.unread
            && self.login_change.is_none()
            && verification(runtime).is_none()
            && !self.is_going()
            && !runtime.auth_needs_update()
    }
}

/// What a check of the sign-in found. It asked the agent that was running:
/// once that one has stopped or is out of reach, what it found, such as that
/// a message can still be sent, is over.
fn verification(runtime: &Runtime) -> Option<&str> {
    let stopped =
        runtime.disconnected || runtime.snapshot.exited && !runtime.snapshot.provider_parked;
    runtime.auth_verification_detail().filter(|_| !stopped)
}

fn claude_login(runtime: &Runtime) -> Option<ClaudeLogin> {
    (runtime.session.launch.provider == Provider::Claude)
        .then(|| runtime.auth_error().and_then(ClaudeLogin::parse))
        .flatten()
}

/// How far the sign-in a chat needs has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SignIn {
    Needed,
    UnderWay,
    /// It worked, `just` now or some time since the chat was refused.
    Worked {
        just: bool,
    },
    /// The account is signed in, and the chat's agent was asked but has yet to
    /// say whether that reaches it.
    Unconfirmed,
}

pub(super) fn sign_in(runtime: &Runtime, recovery: Option<&Recovery>) -> SignIn {
    match recovery {
        Some(recovery) if recovery.just_worked() => SignIn::Worked { just: true },
        Some(recovery) if recovery.is_untried(runtime) => SignIn::Worked { just: false },
        Some(recovery) if recovery.signing_in || recovery.login_change.is_some() => {
            SignIn::UnderWay
        }
        Some(_)
            if runtime.sign_in_was_asked_about()
                && verification(runtime).is_none()
                && !runtime.auth_needs_update() =>
        {
            SignIn::Unconfirmed
        }
        _ => SignIn::Needed,
    }
}

/// The heading of the card that asks for the sign-in.
pub(super) fn heading(runtime: &Runtime, recovery: Option<&Recovery>) -> String {
    let Some(recovery) = recovery else {
        return "Sign-in required · This chat’s account isn’t in Accounts".into();
    };
    let provider = runtime.session.launch.provider.label();
    let state = if matches!(sign_in(runtime, Some(recovery)), SignIn::Worked { .. }) {
        "Signed in".to_owned()
    } else if let Some(login) = claude_login(runtime) {
        login.summary().to_owned()
    } else if runtime.auth_needs_update() {
        format!("{provider} needs an update to sign in")
    } else if runtime.sign_in_lapsed() {
        // An account that never signed in has no sign-in to lose, so only a
        // failure that speaks of one says that it stopped working.
        format!("{provider} sign-in is no longer valid")
    } else {
        format!("{provider} sign-in required")
    };
    format!("{state} · {}", recovery.label)
}

pub(super) fn view(
    runtime: &Runtime,
    recovery: Option<Recovery>,
    enabled: bool,
    waiting_for_workspace: bool,
) -> Element<'static, Message> {
    let target = runtime.target;
    let claude = claude_login(runtime);
    let verification = verification(runtime);
    let title = heading(runtime, recovery.as_ref());
    let open_accounts = || {
        crate::ui_controls::button::secondary("Open Accounts")
            .on_press(Message::AccountUi(account_ui::Action::OpenPane))
            .into()
    };
    // The sign-in worked, so nothing here says it expired; what sends the
    // message again takes this card's place once the provider agrees.
    if recovery.as_ref().is_some_and(Recovery::just_worked) {
        return runtime.failure_card(
            crate::ui_controls::tinted_icon(
                Icon::Check,
                design::LEADING_ICON_SIZE,
                design::success_color,
            ),
            title,
            vec![failure::card_text(
                "Making sure this chat can carry on.".to_owned(),
            )],
            vec![
                crate::ui_controls::button::primary("Sign in again")
                    .instead("Checking…", true)
                    .into(),
            ],
            None,
        );
    }
    let going = recovery.as_ref().is_some_and(Recovery::is_going);
    let unread = recovery
        .as_ref()
        .is_some_and(|recovery| recovery.is_untried(runtime));
    let mut controls = Vec::new();
    let mut captions = Vec::new();
    let mut accounts = None;
    if let Some(recovery) = recovery {
        let pane_enabled = enabled;
        // Once signed in again, the chat stays on its account.
        let elsewhere = recovery.continue_on.filter(|_| !unread);
        let enabled = enabled && runtime.recovery_available() && !recovery.signing_in && !going;
        let draft = recovery.draft;
        // Signing in again can't reach an agent that keeps its sign-in in the
        // locked keyring; only updating it can.
        let needs_update = runtime.auth_needs_update();
        let resumes = runtime.resumes_after_sign_in();
        let again = claude.is_some_and(|login| login != ClaudeLogin::SignedOut);
        let sign_in_label = if unread || again {
            "Sign in again"
        } else {
            "Sign in"
        };
        controls.push(
            if unread || needs_update {
                crate::ui_controls::button::secondary(sign_in_label)
            } else {
                crate::ui_controls::button::primary(sign_in_label)
            }
            .instead("Signing in…", recovery.signing_in)
            .on_press_maybe(enabled.then_some(action(Action::SignIn(target, recovery.account))))
            .into(),
        );
        // A draft's message is back in the composer, whose Send starts the
        // conversation again; a second control here would do the same. An
        // agent too old to read a new sign-in can't resume either. A running
        // one finds the sign-in by itself (see `check_signed_in_chats`), so
        // the reader is asked to only where that isn't enough.
        let asks = verification.is_some()
            || recovery.confirmed
            || unread
            || !runtime.checks_sign_in_itself();
        if !draft && !needs_update && resumes && asks && !going {
            if waiting_for_workspace {
                controls.push(design::caption(WAITING_FOR_WORKSPACE).into());
            } else {
                let resume = if unread {
                    crate::ui_controls::button::primary("Resume chat")
                } else {
                    crate::ui_controls::button::secondary("Resume chat")
                }
                .on_press_maybe(
                    (enabled && recovery.login_change.is_none())
                        .then_some(action(Action::ResumeAfterSignIn(target))),
                );
                // The main one comes first.
                controls.insert(if unread { 0 } else { 1 }, resume.into());
            }
        }
        if let Some(elsewhere) = &elsewhere {
            controls.push(elsewhere.button(target, false, pane_enabled));
            controls.extend(elsewhere.cancel(target));
            accounts = elsewhere.list(target, pane_enabled);
        }
        if let Some(detail) = recovery.login_change {
            captions.push(format!("{detail} Open Accounts to accept that login, or sign in to the expected account before resuming."));
            controls.push(open_accounts());
        }
        captions.extend(verification.map(|detail| format!("{}.", detail.trim_end_matches('.'))));
        // What a check found says what to do next.
        // A chat on its way to another account needs no sign-in now.
        if !going && verification.is_none() {
            let update = needs_update.then(|| {
                let then = if draft {
                    "send your message"
                } else {
                    "start a new chat"
                };
                format!(
                    "Run agy update in {}, then sign in and {then}. This version keeps its sign-in in the desktop keyring, which agents can't read while it's locked.",
                    crate::device::a_terminal()
                )
            });
            let caption = if unread {
                if draft {
                    "The account couldn't be checked. Send your message to try it."
                } else if resumes {
                    "The account couldn't be checked. Resume this chat to try it."
                } else {
                    "The account couldn't be checked. Start a new chat to try it."
                }
            } else if let Some(update) = &update {
                update.as_str()
            } else if draft && runtime.has_unsent_draft() {
                "Sign in, then send your message again. It is still in the message box."
            } else if draft {
                "Sign in, then send a message to start this chat."
            } else if !resumes {
                "Sign in, then start a new chat. This one stopped and can't start again here."
            } else if asks {
                "Sign in, then resume this chat."
            } else {
                "This chat can carry on once you sign in."
            };
            captions.push(if elsewhere.is_some() {
                format!("{caption} Or continue it on another account.")
            } else {
                caption.to_owned()
            });
        }
    } else {
        captions.extend(verification.map(str::to_owned));
        let draft_note = if runtime.composer_has_draft() {
            " Your draft is kept."
        } else {
            ""
        };
        captions.push(format!(
            "Open Accounts to add or link this chat’s account, then return here to sign in and resume.{draft_note}"
        ));
        controls.push(open_accounts());
    }
    let incident = runtime
        .failure_ui
        .incidents
        .iter()
        .find(|incident| incident.active_recovery && !incident.limits());
    let card = runtime.failure_card_below(
        if unread {
            crate::ui_controls::tinted_icon(
                Icon::Check,
                design::LEADING_ICON_SIZE,
                design::success_color,
            )
        } else {
            crate::ui_controls::passive_icon(Icon::Warning, design::LEADING_ICON_SIZE)
        },
        title,
        captions.into_iter().map(failure::card_text).collect(),
        controls,
        accounts,
        incident,
    );
    match incident {
        Some(incident) => widget::container(card)
            .id(runtime.find_anchor(&format!("failure:{}", incident.key)))
            .into(),
        None => card,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod home_tests {
    use super::runs_under_system_home;
    use std::ffi::OsStr;

    fn recipe(home: Option<&str>, unset: bool) -> crate::model::LaunchRecipe {
        crate::model::LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/home/device-user/project".into(),
            environment: home
                .map(|home| ("HOME".to_owned(), home.to_owned()))
                .into_iter()
                .collect(),
            unset_environment: unset.then(|| "HOME".to_owned()).into_iter().collect(),
        }
    }

    /// A device's conversation names the device's HOME, which is the home of
    /// the system account its window knows, whatever this computer's is.
    #[test]
    fn a_recipe_runs_on_the_system_account_only_under_its_home() {
        let device = Some(OsStr::new("/home/device-user"));
        assert!(runs_under_system_home(
            &recipe(Some("/home/device-user"), false),
            device
        ));
        assert!(runs_under_system_home(&recipe(None, false), device));
        assert!(!runs_under_system_home(
            &recipe(Some("/home/someone-else"), false),
            device
        ));
        assert!(!runs_under_system_home(&recipe(None, true), device));
        assert!(
            !runs_under_system_home(&recipe(Some("/home/device-user"), false), None),
            "a HOME no system account is known under is no system account's"
        );
    }
}
