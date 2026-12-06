//! Recovery belongs to the account this conversation actually launched with.
use super::*;

pub(super) struct Recovery {
    pub(super) account: Account,
    label: String,
    signing_in: bool,
    login_change: Option<String>,
    /// Whether the conversation never started: there is nothing to resume,
    /// and the composer's Send starts it once the account is signed in.
    pub(super) draft: bool,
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
    /// daemon connection is gone, or its ended Claude actor resumes in place.
    /// A stopped conversation the daemon still holds would only attach to the
    /// same stopped view again (#4482).
    fn resumes_after_sign_in(&self) -> bool {
        !self.snapshot.exited || !self.connected() || self.resumes_in_place()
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
            draft: runtime.is_draft(),
            signing_in: self.account_sign_in_running(&account),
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
        self.update_account_ui(account_ui::Action::SignIn(account.id()))
    }
}
pub(super) fn view<'a>(
    runtime: &Runtime,
    recovery: Option<Recovery>,
    enabled: bool,
    waiting_for_workspace: bool,
) -> Element<'a, Message> {
    let target = runtime.target;
    let mut controls = Vec::new();
    let known = recovery.is_some();
    let mut login_change = None;
    let mut draft = false;
    let unsent = runtime.has_unsent_draft();
    // Signing in again can't reach an agent that keeps its sign-in in the
    // locked keyring; only updating it can.
    let needs_update = known && runtime.auth_needs_update();
    let resumes = runtime.resumes_after_sign_in();
    let label = if let Some(recovery) = recovery {
        let enabled = enabled && runtime.recovery_available() && !recovery.signing_in;
        draft = recovery.draft;
        let resume_enabled = enabled && recovery.login_change.is_none();
        login_change = recovery.login_change;
        controls.push(
            crate::ui_controls::button::primary("Sign in")
                .instead("Signing in…", recovery.signing_in)
                .on_press_maybe(enabled.then_some(action(Action::SignIn(target, recovery.account))))
                .into(),
        );
        // A draft's message is back in the composer, whose Send starts the
        // conversation again; a second control here would do the same. An
        // agent too old to read a new sign-in can't resume either.
        if !draft && !needs_update && resumes {
            if waiting_for_workspace {
                controls.push(design::caption(WAITING_FOR_WORKSPACE).into());
            } else {
                controls.push(
                    crate::ui_controls::button::secondary("Resume chat")
                        .on_press_maybe(
                            resume_enabled.then_some(action(Action::ResumeAfterSignIn(target))),
                        )
                        .into(),
                );
            }
        }
        controls.push(
            crate::ui_controls::button::secondary("Open accounts")
                .on_press(Message::AccountUi(account_ui::Action::OpenPane))
                .into(),
        );
        // A start that failed may never have had a sign-in to lose.
        format!(
            "{} {} · {}",
            runtime.session.launch.provider.label(),
            if needs_update {
                "needs an update to sign in"
            } else if draft {
                "sign-in required"
            } else {
                "sign-in is no longer valid"
            },
            recovery.label
        )
    } else {
        controls.push(
            crate::ui_controls::button::secondary("Open accounts")
                .on_press(Message::AccountUi(account_ui::Action::OpenPane))
                .into(),
        );
        "Sign-in required · Unregistered session account".into()
    };
    let mut rows = vec![
        design::body(label).into(),
        design::caption(if needs_update && draft { "Run agy update in a terminal, then sign in and send your message. This version keeps its sign-in in the desktop keyring, which agents can't read while it's locked." } else if needs_update { "Run agy update in a terminal, then sign in and start a new chat. This version keeps its sign-in in the desktop keyring, which agents can't read while it's locked." } else if draft && unsent { "Sign in, then send your message again. It is still in the composer." } else if draft { "Sign in, then send a message to start this chat." } else if known && !resumes { "Sign in, then start a new chat. This one stopped and can't start again here." } else if known { "Sign in, then resume this conversation. Your draft is retained." } else { "Open accounts to add or link this session’s account, then return here to sign in and resume. Your draft is retained." }).into(),
        widget::flex_row(controls)
            .spacing(step::GAP_S as u16)
            .into(),
    ];
    for incident in runtime
        .failure_ui
        .incidents
        .iter()
        .filter(|incident| incident.active_recovery)
    {
        rows.push(
            widget::container(runtime.failure_diagnostics(incident, design::base))
                .id(runtime.find_anchor(&format!("failure:{}", incident.key)))
                .into(),
        );
    }
    if let Some(detail) = runtime.auth_verification_detail() {
        rows.insert(
            1,
            design::caption(format!("Sign-in verification: {detail}")).into(),
        );
    }
    if let Some(detail) = login_change {
        rows.insert(1, design::caption(format!("{detail} Open accounts to explicitly accept that login, or sign in to the expected account before resuming.")).into());
    }
    widget::column::with_children(rows)
        .spacing(step::GAP_XS)
        .into()
}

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
