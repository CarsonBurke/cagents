use super::*;

/// How long after an account's models could not be read to try again.
const MODELS_RETRY_AFTER: Millis = 60_000;

/// Says why a sign-in asked for in the browser shows a code. It is said once
/// and goes by itself, as the terminal has the steps.
fn code_instead_notice() -> TransientNotice {
    TransientNotice::success(
        Raised::Asked,
        "Codex's browser sign-in is busy, so this sign-in uses a code. Follow the steps in its terminal.",
    )
}

/// Applies `change` to the device's accounts, which this window last saw as
/// `seen`. Nothing tells a window that they changed there since, and the
/// device then refuses what was made of the old ones, so the change is made
/// once more to those it has now.
pub(super) fn save_on_device(
    seen: Registry,
    change: impl Fn(&mut Registry),
    request: impl Fn(
        crate::device_service::Operation,
    ) -> Result<crate::device_service::Reply, RequestError>,
) -> Result<Registry, RequestError> {
    use crate::device_service::{AccountSnapshot, Operation, Reply};
    let failed = |error: serde_json::Error| RequestError::Failed(error.to_string());
    let save = |mut registry: Registry| {
        let expected_revision = registry.revision();
        change(&mut registry);
        match request(Operation::AccountsUpdate {
            expected_revision,
            registry: serde_json::to_value(registry).map_err(failed)?,
        })? {
            Reply::AccountRegistry(value) => serde_json::from_value(value).map_err(failed),
            _ => Err(RequestError::Failed(
                "The device did not save account preferences".into(),
            )),
        }
    };
    let revision = seen.revision();
    let error = match save(seen) {
        Err(error @ (RequestError::TimedOut(_) | RequestError::Failed(_))) => error,
        settled => return settled,
    };
    let now = match request(Operation::AccountsRead) {
        Ok(Reply::Accounts(value)) => serde_json::from_value::<AccountSnapshot>(value).ok(),
        _ => None,
    };
    match now {
        Some(now) if now.registry.revision() != revision => save(now.registry),
        _ => Err(error),
    }
}

impl Cagents {
    pub(in crate::app) fn resume_catalog_accounts(&self) -> Vec<Account> {
        let mut accounts = self
            .account_ui
            .registry
            .all_accounts(self.account_ui.homes.as_ref());
        accounts = accounts
            .into_iter()
            .map(|account| {
                self.account_ui
                    .account(&account.id())
                    .map_or(account.clone(), |state| state.account.clone())
            })
            .collect();
        accounts.push(Account::system(Provider::Omp));
        accounts.retain(|account| self.account_ui.uses(account.provider));
        accounts
    }
    /// The models, and their efforts, a new conversation's composer offers on
    /// each account.
    pub(in crate::app) fn automation_models(&self) -> crate::automation_ui::Models {
        // Every provider's, even one turned off: an automation saved on it
        // keeps its listed model and efforts. The editor offers the providers.
        crate::automation_ui::Models {
            latest: Provider::ALL
                .into_iter()
                .filter_map(|provider| {
                    let catalog = self.account_ui.catalog(provider)?;
                    Some((provider, catalog.models.clone()))
                })
                .collect(),
            accounts: self
                .account_ui
                .accounts
                .iter()
                .filter_map(|state| {
                    let listed = self
                        .account_ui
                        .catalog_for(state.account.provider, Some(&state.id))?;
                    Some((state.id.clone(), listed.models.clone()))
                })
                .collect(),
        }
    }

    pub(super) fn automation_account_entries(
        &self,
        archived: bool,
    ) -> Vec<crate::automation_ui::AccountChoice> {
        let mut choices: Vec<_> = self
            .account_ui
            .accounts
            .iter()
            .filter(|state| !state.account.is_brokered())
            .filter(|state| {
                state
                    .account
                    .registry_key()
                    .is_some_and(|key| self.account_ui.registry.is_archived(key))
                    == archived
            })
            .map(|state| crate::automation_ui::AccountChoice {
                label: self.account_ui.display_name(state),
                provider: state.account.provider,
                id: state.id.clone(),
                new_chats: !self.account_ui.registry.automatic(state.account.provider)
                    && self.account_ui.registry.is_default(&state.account),
            })
            .collect();
        // Each provider's stay together, in the order the providers came.
        let mut providers: Vec<Provider> = Vec::new();
        for choice in &choices {
            if !providers.contains(&choice.provider) {
                providers.push(choice.provider);
            }
        }
        choices.sort_by_cached_key(|choice| {
            let provider = providers
                .iter()
                .position(|provider| *provider == choice.provider);
            (provider, name_order(&choice.label))
        });
        choices
    }

    pub(in crate::app) fn automation_archived_account_choices(
        &self,
    ) -> Vec<crate::automation_ui::AccountChoice> {
        self.automation_account_entries(true)
    }

    pub(in crate::app) fn automation_account_choices(
        &self,
    ) -> Vec<crate::automation_ui::AccountChoice> {
        let mut choices = self.automation_account_entries(false);
        let omp = Account::system(Provider::Omp);
        if !choices.iter().any(|choice| choice.id == omp.id()) {
            choices.push(crate::automation_ui::AccountChoice {
                label: "Oh My Pi's own login".into(),
                provider: Provider::Omp,
                id: omp.id(),
                new_chats: false,
            });
        }
        choices
    }

    /// The accounts that an automation's run in `repository` may leave although
    /// the automation names them, where nobody chose them for it.
    pub(in crate::app) fn automation_accounts_left(&self, repository: &Path) -> Arc<[AccountId]> {
        use crate::account::routing::Reach;
        let accounts = &self.account_ui;
        accounts
            .accounts
            .iter()
            .filter(|state| {
                let only = match accounts.registry.reach(
                    Some(repository),
                    state.account.provider,
                    Some(&state.account),
                    None,
                    accounts.homes.as_ref(),
                ) {
                    Reach::Stays => return false,
                    Reach::Only(account) => Some(account.id()),
                    Reach::Anywhere => None,
                };
                accounts
                    .alternate_accounts(&state.account, only.as_ref())
                    .any(|other| table::listed(accounts, other))
            })
            .map(|state| state.id.clone())
            .collect()
    }

    /// The usage surfaces and the existing background policy for providers
    /// whose work can go on another account, which is chosen by what each has
    /// left. An Accounts pane behind another tab is not one: it catches up
    /// when it comes back into view.
    pub(super) fn accounts_surface_visible(&self) -> bool {
        self.settings.show_status_bar
            || self.accounts_pane_on_screen()
            || self.start_page_lists_agents()
            || [Provider::Claude, Provider::Codex]
                .into_iter()
                .any(|provider| self.account_ui.chooses_account(provider))
    }

    /// Whether the Accounts pane is open and on screen.
    pub(in crate::app) fn accounts_pane_on_screen(&self) -> bool {
        self.utility_card(&CardKind::Accounts)
            .is_some_and(|card| self.workspace.visibility(card) == Some(VisibilityClass::Visible))
    }

    /// The Accounts pane came into view in the focused window, by a change
    /// of tab, channel or workspace or a dialog closing. Figures older than a
    /// return to the window accepts are read now rather than at the next
    /// tick, after the accounts are found again, as on opening the pane.
    /// Fresh figures, from this window, another or a running conversation,
    /// are not read again, and when nothing would be read the accounts are
    /// not looked for either: going back and forth costs only the read of
    /// which accounts there are.
    pub(in crate::app) fn accounts_pane_shown_again(&mut self) -> Task<Message> {
        if self.account_ui.focus_discovery_pending {
            // The return to the window this came with already does both.
            return Task::none();
        }
        let registry = self.follow_registry();
        let now = now_ms();
        let focused = self.refresh_ui.watching();
        let antigravity = self.antigravity_probes_needed();
        // Omp's accounts are read together, from its record.
        let omp_due =
            self.account_ui.registry_ready && self.account_ui.omp.due(Trigger::Focus, now, focused);
        let due = omp_due
            || self.account_ui.accounts.iter().any(|state| {
                !state.account.is_brokered()
                    && (state.account.provider != Provider::Antigravity || antigravity)
                    && (state.queued_forced_check().is_some()
                        || state.probe.due(Trigger::Focus, now, focused))
            });
        if !due {
            // A device's list comes with its accounts, which looking for them
            // below would have read. This read replaces one still under way,
            // so it asks for as much as any: where the device's agents are
            // now, too, or one just installed there would read as missing.
            return if crate::device::is_remote() {
                self.reload_registry()
            } else {
                registry
            };
        }
        Task::batch([registry, self.locate_accounts(), self.refresh_forecasts()])
    }

    pub(super) fn antigravity_probes_needed(&self) -> bool {
        let provider = Provider::Antigravity;
        if !self.account_ui.uses(provider) || self.account_ui.cli_installed(provider) == Some(false)
        {
            return false;
        }
        self.settings.show_status_bar
            || self.start_page_lists_agents()
            || self
                .workspace
                .mounted_visibility()
                .any(|(card, visibility)| {
                    visibility == VisibilityClass::Visible
                        && match self.cards.get(&card) {
                            Some(CardRuntime::Accounts) => true,
                            Some(CardRuntime::Chat(runtime)) => {
                                runtime.session.launch.provider == provider
                                    && self.account_ui.chooses_account(provider)
                            }
                            _ => false,
                        }
                })
    }

    /// Whether a chat on screen shows a gauge of the account it runs on.
    pub(in crate::app) fn footer_shows_account_usage(&self) -> bool {
        self.workspace
            .mounted_visibility()
            .any(|(card, visibility)| {
                visibility == VisibilityClass::Visible
                    && !self.chat_awaiting_admission(card)
                    && self.unnamed_agent(card).is_none()
                    && match self.cards.get(&card) {
                        Some(CardRuntime::Chat(runtime)) => self
                            .running_account(
                                runtime.session.launch.provider,
                                &runtime.session.launch.recipe,
                            )
                            .is_some_and(|account| account.gauge.is_some()),
                        _ => false,
                    }
            })
    }

    /// Ticks while anything shows account usage. Unfocused, a tick only
    /// moves the clock the figures are read against - "resets in", "updated
    /// ... ago" - since [`Schedule::should_probe`] probes a focused window
    /// alone. A sign-in in progress ticks faster, to notice its terminal
    /// ending.
    pub(in crate::app) fn account_subscription(&self) -> Subscription<Message> {
        // A chat footer's account gauge reads the same clock, but only moves
        // it: its figures are probed only where the accounts are on show.
        let usage = if self.accounts_surface_visible()
            || self.antigravity_probes_needed()
            || self.footer_shows_account_usage()
        {
            cosmic::iced::time::every(TICK).map(|_| Message::AccountUi(Action::Tick))
        } else {
            Subscription::none()
        };
        let logins = if self.account_ui.logins.iter().any(|login| {
            matches!(
                login.phase,
                LoginPhase::Waiting | LoginPhase::SaveWaiting | LoginPhase::DiscardWaiting
            )
        }) {
            cosmic::iced::time::every(LOGIN_TICK).map(|_| Message::AccountUi(Action::LoginTick))
        } else {
            Subscription::none()
        };
        let clock = if self.start_page_checking() {
            cosmic::iced::time::every(CLOCK_TICK).map(|_| Message::AccountUi(Action::Clock))
        } else {
            Subscription::none()
        };
        Subscription::batch([usage, logins, clock])
    }

    /// Reads the registry - finishing, under its lock, any removal an earlier
    /// run was interrupted in - what earlier probes, from this window or
    /// another, left in the cache, and which accounts have a CLI to ask.
    ///
    /// It does not wait on the reader's shell for where a terminal would look
    /// for the CLIs: a slow startup file would hold back every figure the
    /// cache already has. Until the shell answers, the interface's own
    /// `PATH` stands in, and [`Self::locate_accounts`] looks again after.
    ///
    /// Omp's usage record is read beside it, on its own: a read that waits
    /// on Omp writing holds back no other account.
    pub(in crate::app) fn load_accounts(&mut self) -> Task<Message> {
        if crate::device::is_remote() {
            return self.load_device_accounts(crate::device_service::Operation::AccountsRead);
        }
        let generation = self.account_ui.begin_discovery();
        let store = self.account_ui.store.clone();
        let homes = self.account_ui.homes.clone();
        let cache = self.account_ui.cache.clone();
        let load = cosmic::task::future(async move {
            let provisional = !probe::shell_asked();
            let search_path = probe::current_search_path();
            let loaded = tokio::task::spawn_blocking(move || {
                let registry = match (&store, &homes) {
                    (Some(store), Some(homes)) => store
                        .load_and_sweep(homes)
                        .map_err(|error| error.to_string()),
                    (Some(store), None) => store.load().map_err(|error| error.to_string()),
                    _ => Ok(Registry::default()),
                };
                let accounts = registry
                    .as_ref()
                    .map(|registry| registry.accounts(homes.as_ref()))
                    .unwrap_or_else(|_| Account::system_accounts().into());
                let now = now_ms();
                let installed = probe::provider_installations(search_path.as_deref());
                let restored = restore(&accounts, cache.as_ref(), now, &installed, provisional);
                let catalogs = cache
                    .as_ref()
                    .map(|cache| cache.catalog_observations(now))
                    .unwrap_or_default();
                let keys: Vec<_> = accounts
                    .iter()
                    .map(|account| (account.provider, account.id(), account.cache_key()))
                    .collect();
                let account_catalogs = account_catalogs(
                    &cache
                        .as_ref()
                        .map(|cache| cache.account_catalogs(now))
                        .unwrap_or_default(),
                    keys.iter()
                        .map(|(provider, id, key)| (*provider, id.clone(), key.as_deref())),
                );
                // Not while the registry cannot be read, or its accounts' homes
                // cannot be found, which would take every added account for
                // one since removed.
                if let (Some(cache), Ok(_), Some(_)) = (&cache, &registry, &homes) {
                    let keep = accounts
                        .iter()
                        .filter_map(Account::cache_key)
                        .chain(Account::system(Provider::Omp).models_key())
                        .collect();
                    if let Err(error) = cache.prune(&keep, now) {
                        tracing::debug!(%error, "the account usage cache could not be pruned");
                    }
                }
                Loaded {
                    generation,
                    registry,
                    restored,
                    catalogs,
                    account_catalogs,
                    installed,
                    provisional,
                }
            })
            .await
            .unwrap_or_else(|_| Loaded {
                generation,
                registry: Err("The accounts could not be read".into()),
                restored: Vec::new(),
                catalogs: BTreeMap::new(),
                account_catalogs: AccountCatalogs::new(),
                installed: BTreeMap::new(),
                provisional,
            });
            Message::AccountUi(Action::Loaded(Box::new(loaded)))
        });
        match self.start_omp_read() {
            Some(read) => Task::batch([load, read]),
            None => load,
        }
    }

    /// Judges again, on the shell's `PATH`, which accounts have a CLI to ask,
    /// restoring what the cache has for any found only there.
    pub(in crate::app) fn locate_accounts(&mut self) -> Task<Message> {
        self.locate_accounts_for(None)
    }

    #[cfg(test)]
    pub(in crate::app) fn fail_startup_registry_read_for_test(&mut self, provisional: bool) {
        let generation = self.account_ui.discovery_generation;
        drop(
            self.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
                generation,
                registry: Err("registry unreadable".into()),
                restored: Vec::new(),
                catalogs: BTreeMap::new(),
                account_catalogs: AccountCatalogs::new(),
                installed: BTreeMap::new(),
                provisional,
            })))),
        );
    }

    pub(super) fn locate_accounts_for(
        &mut self,
        manual: Option<(AccountId, u64)>,
    ) -> Task<Message> {
        // A device window learns which CLIs exist from its device's accounts
        // snapshot; this computer's PATH would describe the wrong machine.
        if let Some((id, owner)) = manual {
            self.account_ui.discovery_manual.insert(id, owner);
        }
        if crate::device::is_remote() {
            return self.load_device_accounts(crate::device_service::Operation::AccountsRefresh);
        }
        let generation = self.account_ui.begin_discovery();
        let owners = self.account_ui.discovery_owners();
        let accounts: Vec<Account> = self
            .account_ui
            .accounts
            .iter()
            // Omp's accounts have no home or CLI of their own to find.
            .filter(|state| !state.account.is_brokered())
            .map(|state| state.account.clone())
            .collect();
        let cache = self.account_ui.cache.clone();
        cosmic::task::future(async move {
            let search_path = probe::refresh_search_path().await;
            let (restored, installed) = tokio::task::spawn_blocking(move || {
                let installed = probe::provider_installations(search_path.as_deref());
                (
                    restore(&accounts, cache.as_ref(), now_ms(), &installed, false),
                    installed,
                )
            })
            .await
            .unwrap_or_default();
            Message::AccountUi(Action::Located {
                generation,
                owners,
                restored,
                installed,
            })
        })
    }

    pub(super) fn load_device_accounts(
        &mut self,
        operation: crate::device_service::Operation,
    ) -> Task<Message> {
        let generation = self.account_ui.begin_discovery();
        #[cfg(test)]
        {
            self.account_ui.device_read = Some(operation.clone());
        }
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(move || {
                    match crate::device_service::request(operation)? {
                        crate::device_service::Reply::Accounts(value) => {
                            serde_json::from_value(value).map_err(|error| error.to_string())
                        }
                        _ => Err("The device did not return its accounts".into()),
                    }
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::AccountUi(Action::RemoteLoaded(generation, result.map(Box::new)))
        })
    }

    /// Reads the registry again, for what another window changed.
    pub(in crate::app) fn reload_registry(&mut self) -> Task<Message> {
        if crate::device::is_remote() {
            return self.load_device_accounts(crate::device_service::Operation::AccountsRefresh);
        }
        let Some(store) = self.account_ui.store.clone() else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || store.load())
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
            Message::AccountUi(Action::RegistryLoaded(result.map(Box::new)))
        })
    }

    /// Reads the registry again while its accounts are on show: `cagents
    /// account` can change it from a terminal of this very window, which then
    /// has no return to notice. A device's list is read with its accounts,
    /// as the pane opens or comes into view and as the window is returned to,
    /// rather than over the link at each tick.
    fn follow_registry(&mut self) -> Task<Message> {
        if crate::device::is_remote() {
            return Task::none();
        }
        self.reload_registry()
    }

    /// Applies `change` to the registry on the blocking pool and reports the
    /// result as [`Action::Saved`].
    pub(super) fn save_registry(
        &mut self,
        origin: RegistrySaveOrigin,
        change: impl Fn(&mut Registry) + Send + 'static,
    ) -> Task<Message> {
        if crate::device::is_remote() {
            let seen = self.account_ui.registry.clone();
            return cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    save_on_device(seen, change, crate::device_service::request_unless_busy)
                })
                .await
                .map_err(|error| RequestError::Failed(error.to_string()))
                .and_then(|result| result);
                Message::AccountUi(Action::Saved {
                    origin,
                    result: result.map(Box::new),
                })
            });
        }
        let Some(store) = self.account_ui.store.clone() else {
            // A window without a configuration directory keeps its choices
            // for as long as it runs.
            let mut registry = self.account_ui.registry.clone();
            change(&mut registry);
            self.account_ui.set_registry(registry);
            return Task::none();
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || store.update(change))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| {
                    result
                        .map(|(registry, ())| registry)
                        .map_err(|error| error.to_string())
                })
                .map_err(RequestError::Failed);
            Message::AccountUi(Action::Saved {
                origin,
                result: result.map(Box::new),
            })
        })
    }

    /// What the forecasts and the ranking of accounts go by.
    pub(super) fn forecast_inputs(&self) -> Vec<forecast::Input> {
        let state = &self.account_ui;
        state
            .accounts
            .iter()
            .filter(|account| !account.account.is_brokered())
            .map(|account| {
                let usage = account.usage();
                forecast::Input {
                    id: account.id.clone(),
                    name: state.display_name(account),
                    cache_key: state.remote_cache_keys.get(&account.id).cloned(),
                    account: account.account.clone(),
                    snapshot: usage.snapshot.clone(),
                    listed: table::listed(state, account),
                    enabled: usage.present
                        && state.listed(account)
                        && state.login_conflict(account).is_none(),
                    signed_in: usage.present
                        && usage
                            .snapshot
                            .as_ref()
                            .is_some_and(|snapshot| snapshot.status != UsageStatus::NeedsLogin),
                }
            })
            .collect()
    }

    /// Computes the forecasts again on the blocking pool, while the pane, a
    /// popover or a composer's account choice shows them: the figures may
    /// have moved, the history file may have grown, and a reading ages into
    /// staleness by itself.
    ///
    /// Which account comes first follows the readings whatever is shown,
    /// since the status bar always is.
    pub(in crate::app) fn refresh_forecasts(&mut self) -> Task<Message> {
        let inputs = self.forecast_inputs();
        self.account_ui.leads = forecast::leads(&inputs, now_ms());
        let shown = self.utility_card(&CardKind::Accounts).is_some()
            || self.accounts_popup_is_open()
            || self.chat_account_choice_is_open();
        if !shown {
            return Task::none();
        }
        let remote = crate::device::is_remote();
        let cache = self.account_ui.cache.clone();
        if !remote && cache.is_none() {
            return Task::none();
        }
        if self.account_ui.forecasting {
            self.account_ui.forecast_again = true;
            return Task::none();
        }
        self.account_ui.forecasting = true;
        let previous = self.account_ui.forecasts.clone();
        let range = self.account_ui.table.range;
        cosmic::task::future(async move {
            let forecasts = tokio::task::spawn_blocking(move || {
                if remote {
                    forecast::compute_remote(inputs, &previous, now_ms(), range)
                } else if let Some(cache) = cache {
                    forecast::compute(inputs, &cache, &previous, now_ms(), range)
                } else {
                    forecast::Forecasts::default()
                }
            })
            .await
            .unwrap_or_default();
            Message::AccountUi(Action::Forecasted(Arc::new(forecasts)))
        })
    }

    /// The status bar was shown or hidden, or the Accounts pane opened.
    pub(in crate::app) fn accounts_surface_changed(&mut self) -> Task<Message> {
        if !self.settings.show_status_bar {
            self.close_account_popover();
        }
        Task::batch([self.follow_registry(), self.locate_accounts()])
    }

    /// Called with the main window's focus changes, after `refresh_ui` has
    /// recorded them; `regained` is whether the window was unfocused before.
    pub(in crate::app) fn accounts_focus_changed(
        &mut self,
        focused: bool,
        regained: bool,
    ) -> Task<Message> {
        if !focused {
            // An anchored popup outliving the reader's attention would still
            // be open, over stale figures, when they come back.
            self.close_account_popover();
            self.account_ui.table.close_popups();
        }
        if !regained {
            return Task::none();
        }
        self.accounts_watching_regained()
    }

    /// Refreshes account discovery and registry when the main window begins
    /// watching again (regaining focus on compositors without occlusion, or
    /// becoming unoccluded).
    pub(in crate::app) fn accounts_watching_regained(&mut self) -> Task<Message> {
        self.account_ui.focus_discovery_pending = true;
        self.account_ui.look_again();
        let discovery = if crate::device::is_remote() {
            Task::none() // reload_registry already refreshes remote CLI presence.
        } else {
            self.locate_accounts()
        };
        Task::batch([self.reload_registry(), discovery])
    }

    /// The person came back to a page listing which agents are signed in,
    /// perhaps from a terminal where they changed that.
    pub(in crate::app) fn recheck_signed_out_accounts(&mut self) {
        let now = now_ms();
        for state in &mut self.account_ui.accounts {
            state.probe.recheck_signed_out(now);
        }
    }

    /// The question the open account menu asks, with what dismisses it.
    pub(in crate::app) fn account_menu_asks(&self) -> Option<(dialog_ui::Question, Action)> {
        let table = &self.account_ui.table;
        let asks = |about: &Option<AccountId>| about.is_some() && table.menu == *about;
        if asks(&table.confirm_remove) {
            Some((dialog_ui::Question::ForgetHome, Action::RemoveCancel))
        } else if asks(&table.confirm_shared) {
            Some((
                dialog_ui::Question::DeleteOwnSettings,
                Action::OwnSettingsCancel,
            ))
        } else {
            None
        }
    }

    /// The account asked whether to spend one of its usage resets.
    ///
    /// With `in_popover`, only one asked in the open account popover, which
    /// is in front of every pane; otherwise only one asked anywhere else.
    pub(in crate::app) fn usage_reset_asked(&self, in_popover: bool) -> Option<AccountId> {
        self.account_ui
            .accounts
            .iter()
            .find(|state| {
                state
                    .reset
                    .asked_on()
                    .is_some_and(|surface| self.reset_in_popover(surface) == in_popover)
            })
            .map(|state| state.id.clone())
    }

    pub(super) fn reset_in_popover(&self, surface: &str) -> bool {
        surface == "popover" && self.account_popover().is_some()
    }

    /// Whether a usage reset asked on `surface` is in front of the person:
    /// in the open account popover, or in the focused pane.
    pub(super) fn reset_in_front(&self, surface: &str) -> bool {
        if self.reset_in_popover(surface) {
            return true;
        }
        let Some(card) = self.workspace.focused() else {
            return false;
        };
        match surface {
            "accounts" => matches!(self.cards.get(&card), Some(CardRuntime::Accounts)),
            _ => surface
                .strip_prefix("chat/")
                .and_then(|rest| rest.split('/').next())
                .is_some_and(|asked| asked == card.to_string()),
        }
    }

    /// Whether the status bar's accounts popup is open: a chrome popup, open
    /// from one of the bar's account controls.
    pub(in crate::app) fn accounts_popup_is_open(&self) -> bool {
        self.accounts_popup_scope().is_some()
    }

    /// Which accounts the open accounts popup is about, if it is open.
    pub(in crate::app) fn accounts_popup_scope(&self) -> Option<PopupScope> {
        match self.chrome_ui.open_popup() {
            Some(chrome_ui::Popup::Accounts(scope)) => Some(scope),
            _ => None,
        }
    }

    /// The account whose details the open accounts popup shows: the one
    /// opened, or the only one of its scope. None while it lists them.
    pub(super) fn account_popover(&self) -> Option<&AccountState> {
        let scope = self.accounts_popup_scope()?;
        match &self.account_ui.popover {
            Some(id) => self.account_ui.account(id),
            // A list of one is that one's details.
            None => match self.scope_accounts(scope).as_slice() {
                [only] => Some(*only),
                _ => None,
            },
        }
    }

    /// Closes the status bar's accounts popup; whether it was open.
    pub(super) fn close_account_popover(&mut self) -> bool {
        let open = self.accounts_popup_is_open();
        if open {
            self.chrome_ui.close();
        }
        self.account_ui.popover = None;
        self.account_ui.popover_bar_choices = false;
        open
    }

    /// Keeps the accounts popup and what it shows together, however either
    /// went: the popup closing, or another taking its place, forgets the
    /// account; the account leaving its scope, or its agent being turned
    /// off, goes back to the list; and with nothing left to list, the popup
    /// closes.
    pub(in crate::app) fn reconcile_account_popover(&mut self) {
        let Some(scope) = self.accounts_popup_scope() else {
            if self.account_ui.popover.is_some() {
                self.account_ui.popover = None;
                self.account_ui.popover_bar_choices = false;
            }
            return;
        };
        let listed = self.scope_accounts(scope);
        if listed.is_empty() {
            self.close_account_popover();
        } else if self
            .account_ui
            .popover
            .as_ref()
            .is_some_and(|id| !listed.iter().any(|account| &account.id == id))
        {
            self.account_ui.popover = None;
            self.account_ui.popover_bar_choices = false;
        }
    }

    /// Escape in the open account popover or menu: withdraws the question
    /// it asks, else dismisses it back to `opener`.
    pub(in crate::app) fn escape_account_popup(&mut self, opener: widget::Id) -> Task<Message> {
        if self.accounts_popup_is_open() {
            if let Some(id) = self.usage_reset_asked(true) {
                return self.update_account_ui(Action::ResetCancel(id));
            }
        } else if let Some((_, dismiss)) = self.account_menu_asks() {
            return self.update_account_ui(dismiss);
        }
        self.update_account_ui(Action::Dismiss(opener))
    }

    /// The control the open account popover or menu returns the keyboard
    /// to, when one is open.
    pub(super) fn account_escape_opener(&self) -> Option<widget::Id> {
        let state = &self.account_ui;
        if let Some(scope) = self.accounts_popup_scope() {
            return Some(scope.opener());
        }
        if state.table.add_menu {
            return Some(table::add_id());
        }
        if let Some(provider) = state.table.provider_menu {
            return Some(table::provider_menu_id(provider));
        }
        state.table.menu.as_ref().map(table::menu_id)
    }

    /// Closes the account popups and withdraws their question, for a dialog
    /// opened over them.
    pub(in crate::app) fn close_account_popups(&mut self) {
        for state in &mut self.account_ui.accounts {
            state.reset.confirmation = None;
        }
        if self.accounts_popup_is_open() || self.account_ui.table.has_popup() {
            self.close_account_popover();
            self.account_ui.table.close_popups();
        }
    }

    /// The account popups' share of a key event, like the chrome's popups:
    /// Escape closes them before anything behind.
    pub(in crate::app) fn account_key_event(
        &mut self,
        event: &keyboard::Event,
    ) -> Option<Task<Message>> {
        if !self.accounts_popup_is_open() && !self.account_ui.table.has_popup() {
            return None;
        }
        // The popover and menus answer Escape on their own surfaces; this
        // answers it while they are not drawn, and for a rename.
        is_escape_press(event).then(|| {
            if let Some(opener) = self.account_escape_opener() {
                return self.update_account_ui(Action::Dismiss(opener));
            }
            // The pane can be open behind the one being typed in, which keeps
            // the keyboard.
            self.cancel_account_rename()
                .or_else(|| self.cancel_account_link())
                .map_or_else(Task::none, |opener| {
                    workspace_widget::focus_if_unheld(opener).map(cosmic::Action::App)
                })
        })
    }

    /// Gives up on the rename in progress, and returns the control it was
    /// opened from.
    fn cancel_account_rename(&mut self) -> Option<widget::Id> {
        let (id, _) = self.account_ui.table.rename.take()?;
        Some(table::menu_id(&id))
    }

    /// Gives up on linking an existing home, unless it is being read, and
    /// returns the control the form was opened from.
    fn cancel_account_link(&mut self) -> Option<widget::Id> {
        if self.account_ui.table.linking {
            return None;
        }
        self.account_ui.table.link.take()?;
        // Giving up on the link is an answer to why it failed.
        self.resolve_notice(NoticeKey::AccountLink);
        Some(table::add_id())
    }

    pub(super) fn probe_accounts(&mut self, trigger: Trigger) -> Task<Message> {
        self.probe_due_accounts(trigger, false)
    }

    pub(super) fn probe_due_accounts(
        &mut self,
        trigger: Trigger,
        refocused: bool,
    ) -> Task<Message> {
        let now = now_ms();
        self.account_ui.now_ms = now;
        let newly_bound = self.refresh_chat_limit_accounts();
        let visible = self.accounts_surface_visible();
        let antigravity = self.antigravity_probes_needed();
        let requests = self
            .account_ui
            .accounts
            .iter()
            .filter(|account| !account.account.is_brokered())
            .filter_map(|account| {
                let visible = if account.account.provider == Provider::Antigravity {
                    antigravity
                } else {
                    visible
                };
                // A row can disappear before its completion drains this queue.
                // Keep waiting explicit checks independent of automatic refreshes.
                let trigger = match account.queued_forced_check() {
                    Some(trigger) => trigger,
                    _ if visible
                        && !(refocused
                            && account.sign_in_terminal.is_none()
                            && account.probe.has_fresh_cached_usage(now)) =>
                    {
                        trigger
                    }
                    _ => return None,
                };
                self.account_ui
                    .probe_policy_ready(&account.id, trigger, now)
                    .then(|| (account.id.clone(), trigger))
            })
            .collect::<Vec<_>>();
        let omp = if visible && (self.account_ui.registry_ready || trigger == Trigger::Manual) {
            self.read_omp(trigger, now)
        } else {
            None
        };
        Task::batch(
            requests
                .iter()
                .filter_map(|(id, trigger)| self.probe_account(id, *trigger, now))
                .chain(omp)
                .chain(std::iter::once(newly_bound)),
        )
    }

    /// Ask only the alternatives that need new quota evidence to route a send.
    /// The existing probe owner still fences replies against relinks and sign-ins.
    pub(in crate::app) fn refresh_routing_accounts(
        &mut self,
        current: &Account,
        only: Option<&AccountId>,
    ) -> (BTreeSet<AccountId>, Task<Message>) {
        let now = now_ms();
        let candidates: Vec<_> = self
            .account_ui
            .alternate_accounts(current, only)
            .filter(|candidate| {
                candidate.usage().present
                    && candidate.sign_in_terminal.is_none()
                    && !candidate.schedule().awaiting_login(now)
            })
            .filter(|candidate| {
                candidate.probe.usage_invalidated(now)
                    || candidate
                        .probe
                        .snapshot()
                        .is_none_or(|snapshot| !account::routing::fresh(snapshot, now))
            })
            .map(|candidate| candidate.id.clone())
            .collect();
        let mut waiting = BTreeSet::new();
        let mut tasks = Vec::new();
        for id in candidates {
            if let Some(task) = self.probe_account(&id, Trigger::Fallback, now) {
                tasks.push(task);
                waiting.insert(id);
            } else if self
                .account_ui
                .account(&id)
                .is_some_and(|state| state.schedule().in_flight(now))
            {
                waiting.insert(id);
            }
        }
        (waiting, Task::batch(tasks))
    }

    /// New classified rejections invalidate partial live reports as evidence
    /// of reset inventory. One queued forced read survives an older probe.
    /// For a provider that reports no usage, a conversation's report that its
    /// sign-in or allowance needs attention is what the chip should show.
    pub(in crate::app) fn account_limit_reported(
        &mut self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Task<Message> {
        let Some(id) = self.reporting_account(provider, recipe) else {
            return Task::none();
        };
        let now = now_ms();
        if let Some(state) = self.account_ui.account_mut(&id) {
            state.limit_refresh_identity = Some(state.usage().identity.clone());
            if state.queued != Some(Trigger::Manual) {
                state.queued = Some(Trigger::Limit);
            }
        }
        self.probe_account(&id, Trigger::Limit, now)
            .unwrap_or_else(Task::none)
    }

    /// The account a conversation's rejection is reported against: the one
    /// it runs on, or for Muse, whose conversations all run on its own
    /// sign-in, the system account.
    pub(super) fn reporting_account(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Option<AccountId> {
        match provider {
            Provider::Claude | Provider::Codex | Provider::Antigravity => {
                self.chat_account(provider, recipe)
            }
            Provider::Muse | Provider::OpenCode | Provider::Vibe => {
                let id = Account::system(provider).id();
                self.account_ui.account(&id).is_some().then_some(id)
            }
            Provider::Omp => None,
        }
    }

    /// Account discovery can bind a previously unknown launch home. Keep the
    /// occurrence on its runtime until that exact recipe resolves; never guess
    /// a default account for a rejection.
    pub(in crate::app) fn refresh_chat_limit_accounts(&mut self) -> Task<Message> {
        let mut requests = Vec::new();
        for (card, visibility) in self.workspace.mounted_visibility() {
            if visibility != VisibilityClass::Visible {
                continue;
            }
            let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
                continue;
            };
            if runtime.limit_refresh_pending
                && runtime.is_visible()
                && self
                    .reporting_account(
                        runtime.session.launch.provider,
                        &runtime.session.launch.recipe,
                    )
                    .is_some()
            {
                requests.push((card, runtime.session.launch.clone()));
            }
        }
        if requests.is_empty() {
            return Task::none();
        }
        let mut tasks = Vec::with_capacity(requests.len());
        for (card, launch) in requests {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                runtime.limit_refresh_pending = false;
            }
            tasks.push(self.account_limit_reported(launch.provider, &launch.recipe));
        }
        Task::batch(tasks)
    }

    pub(super) fn arm_limit_wake(&mut self, id: &AccountId, now: Millis) -> Option<Task<Message>> {
        if !self.refresh_ui.watching()
            || !self.account_ui.probe_policy_ready(id, Trigger::Limit, now)
        {
            return None;
        }
        let state = self.account_ui.account_mut(id)?;
        if state.queued != Some(Trigger::Limit) || state.reset.in_flight() {
            return None;
        }
        let deadline = state
            .schedule()
            .limit_ready_at(now)
            .filter(|deadline| *deadline > now)?;
        if state
            .limit_wake
            .is_some_and(|(_, pending)| pending == deadline)
        {
            return None;
        }
        state.next_limit_wake = state.next_limit_wake.wrapping_add(1);
        let generation = state.next_limit_wake;
        state.limit_wake = Some((generation, deadline));
        let owner = state.owner;
        let id = id.clone();
        Some(cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(deadline.saturating_sub(now))).await;
            Message::AccountUi(Action::LimitReady {
                id,
                owner,
                generation,
            })
        }))
    }

    /// Checks an account whose settings just changed. A check under way may
    /// have read the old ones, and one made a moment ago did, so where either
    /// holds this one back it follows as soon as it may.
    fn check_changed_account(&mut self, id: &AccountId, now: Millis) -> Task<Message> {
        if let Some(check) = self.probe_account(id, Trigger::Manual, now) {
            return check;
        }
        if let Some(state) = self.account_ui.account_mut(id)
            && !state.schedule().manual_ready(now)
        {
            state.queued = Some(Trigger::Manual);
        }
        Task::none()
    }

    pub(super) fn probe_account(
        &mut self,
        id: &AccountId,
        trigger: Trigger,
        now: Millis,
    ) -> Option<Task<Message>> {
        let state = self.account_ui.account(id)?;
        let provider = state.account.provider;
        let trigger = match trigger {
            Trigger::Fallback if state.queued_forced_check().is_some() => return None,
            Trigger::Manual | Trigger::Fallback => trigger,
            _ => state.queued_forced_check().unwrap_or(trigger),
        };
        if self.account_ui.focus_discovery_pending
            && matches!(trigger, Trigger::Tick | Trigger::Focus)
            && state.sign_in_terminal.is_none()
            && !state.schedule().awaiting_login(now)
        {
            return None;
        }
        // A rejection or its delayed retry can reach this entry point
        // without passing through the periodic visibility check.
        if provider == Provider::Antigravity
            && trigger != Trigger::Manual
            && !self.antigravity_probes_needed()
        {
            let state = self.account_ui.account_mut(id)?;
            if state.queued != Some(Trigger::Manual) {
                state.queued = None;
            }
            state.limit_refresh_identity = None;
            state.limit_wake = None;
            return None;
        }
        // Other providers can need fresh figures in an open conversation
        // even after being turned off, for reset and automatic routing.
        if trigger != Trigger::Limit
            && !self.account_ui.uses(provider)
            && !self.chat_open_on(provider)
        {
            return None;
        }
        if trigger == Trigger::Limit {
            let state = self.account_ui.account_mut(id)?;
            if !state
                .limit_refresh_identity
                .as_ref()
                .is_some_and(|expected| {
                    expected.as_ref().is_none_or(|identity| {
                        same_usage_login(Some(identity), state.usage().identity.as_ref())
                    })
                })
            {
                state.limit_refresh_identity = None;
                state.limit_wake = None;
                state.queued = None;
                return None;
            }
        }
        // Focus can also arrive through a popover, a live login report or a
        // queued probe. All automatic paths wait for policy, except an
        // already explicit account-specific sign-in that needs verification.
        if !self.account_ui.probe_policy_ready(id, trigger, now) {
            return None;
        }
        if self.account_ui.account(id)?.reset.in_flight() {
            return None;
        }
        self.refresh_login_watch(id, now);
        let focused = self.refresh_ui.watching();
        let cache = self.account_ui.cache.clone();
        let account = &self.account_ui.account(id)?.account;
        // Omp's accounts are asked about together, by reading its record.
        if account.is_brokered() {
            return self.read_omp(trigger, now);
        }
        if account
            .registry_key()
            .is_some_and(|key| self.account_ui.registry.is_archived(key))
        {
            return None;
        }
        let provider = account.provider;
        // A fresh discovery already answered this question without starting
        // the CLI. Do not repeatedly prepare missing-CLI probes or spend a
        // manual attempt; explicit Refresh rediscovers before reaching here.
        if self.account_ui.installed.get(&provider) == Some(&false) {
            return None;
        }
        let busy = trigger != Trigger::Fallback && self.account_ui.provider_busy(provider, id, now);
        let state = self.account_ui.account_mut(id)?;
        let request = match state.probe.admit(trigger, now, focused, busy) {
            Admission::Idle => return None,
            Admission::RetryLimit => return self.arm_limit_wake(id, now),
            Admission::Queue(trigger) => {
                state.queued = Some(match (state.queued, trigger) {
                    (Some(Trigger::Manual), _) | (_, Trigger::Manual) => Trigger::Manual,
                    (Some(Trigger::Limit), _) | (_, Trigger::Limit) => Trigger::Limit,
                    (Some(Trigger::Focus), _) | (_, Trigger::Focus) => Trigger::Focus,
                    _ => Trigger::Tick,
                });
                return None;
            }
            Admission::Read(request) => request,
        };
        state.queued = None;
        state.limit_wake = None;
        let trigger = request.trigger();
        if matches!(trigger, Trigger::Limit | Trigger::Manual) {
            state.limit_refresh_identity = None;
        }
        if trigger == Trigger::Fallback {
            let account = request.account().clone();
            return Some(cosmic::task::future(async move {
                let read = async {
                    let permit = ROUTING_READS
                        .acquire()
                        .await
                        .map_err(|error| error.to_string())?;
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        crate::device_service::refresh_routing_usage(account)
                    })
                    .await
                    .map_err(|error| error.to_string())?
                };
                let outcome = tokio::time::timeout(probe::ROUTING_TIMEOUT, read)
                    .await
                    .unwrap_or_else(|_| Err("Account usage did not refresh in time".into()))
                    .unwrap_or_else(|error| Outcome::Failed(error.into()));
                Message::AccountUi(Action::ProbeFinished(request.answered(outcome, false)))
            }));
        }
        let account = request.account().clone();
        let force = request.force();
        let login_changed = request.refresh_profile();
        let invalidate_plan = login_changed
            .then(|| cache.clone().zip(account.cache_key()))
            .flatten();
        let signed_in = request.record_finished_login();
        let settle = signed_in
            .then(|| cache.clone().map(|cache| (cache, account.clone())))
            .flatten();
        let probe = cosmic::task::future(async move {
            if !crate::device::is_remote()
                && let Some((cache, key)) = invalidate_plan
            {
                let invalidated = tokio::task::spawn_blocking(move || cache.invalidate_plan(&key))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result.map_err(|error| error.to_string()));
                if let Err(error) = invalidated {
                    let outcome = Outcome::Failed(
                        format!("The signed-in account’s plan could not be refreshed: {error}")
                            .into(),
                    );
                    return Message::AccountUi(Action::ProbeFinished(
                        request.answered(outcome, false),
                    ));
                }
            }
            if let Some((cache, account)) = settle
                && !crate::device::is_remote()
            {
                let settled =
                    tokio::task::spawn_blocking(move || probe::record_sign_in(&account, &cache))
                        .await;
                if let Ok(Err(error)) = settled {
                    tracing::debug!(%error, "cannot record the finished sign-in");
                }
            }
            let outcome = if crate::device::is_remote() {
                // The device settles whose login it is itself: only it knows
                // whether the account can have a second record.
                use crate::terminal_ipc::named::SignIn;
                let sign_in = if signed_in {
                    SignIn::Finished
                } else if login_changed {
                    SignIn::Possible
                } else {
                    SignIn::Unknown
                };
                tokio::task::spawn_blocking(move || {
                    crate::device_service::check_account(account, force || login_changed, sign_in)
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
                .unwrap_or_else(|error| Outcome::Failed(error.into()))
            } else if force && login_changed {
                probe::run_after_sign_in(account, cache).await
            } else {
                probe::run(account, cache, force).await
            };
            let profile_refreshed = login_changed
                && (!crate::device::is_remote() || matches!(outcome, Outcome::Answered { .. }));
            Message::AccountUi(Action::ProbeFinished(
                request.answered(outcome, profile_refreshed),
            ))
        });
        // A failed check's Try again comes back the moment its debounce
        // lifts, rather than on whichever tick next reads the clock.
        let Some(ready_at) = state
            .schedule()
            .manual_ready_at()
            .filter(|_| trigger == Trigger::Manual)
        else {
            return Some(probe);
        };
        let wait = Duration::from_millis(ready_at.saturating_sub(now));
        Some(Task::batch([
            probe,
            cosmic::task::future(async move {
                tokio::time::sleep(wait).await;
                Message::AccountUi(Action::ManualReady)
            }),
        ]))
    }

    /// Reads Omp's usage record on the blocking pool, if `trigger` makes it
    /// due. A manual refresh of one of its accounts is a refresh of all of
    /// them, since they are one read: each shows it under way, and each is
    /// debounced. The reads a tick makes are too quick and too frequent to
    /// show.
    pub(super) fn read_omp(&mut self, trigger: Trigger, now: Millis) -> Option<Task<Message>> {
        let focused = self.refresh_ui.watching();
        let omp = &mut self.account_ui.omp;
        if !omp.due(trigger, now, focused) {
            return None;
        }
        let brokered = || {
            self.account_ui
                .accounts
                .iter()
                .filter(|state| state.account.is_brokered())
        };
        if trigger == Trigger::Manual && !brokered().all(|state| state.schedule().manual_ready(now))
        {
            return None;
        }
        let read = self.start_omp_read()?;
        let mut ready_at = None;
        if trigger == Trigger::Manual {
            for state in &mut self.account_ui.accounts {
                if state.account.is_brokered() {
                    state.probe.start_brokered_read(now);
                    ready_at = ready_at.or(state.schedule().manual_ready_at());
                }
            }
        }
        let Some(ready_at) = ready_at else {
            return Some(read);
        };
        let wait = Duration::from_millis(ready_at.saturating_sub(now));
        Some(Task::batch([
            read,
            cosmic::task::future(async move {
                tokio::time::sleep(wait).await;
                Message::AccountUi(Action::ManualReady)
            }),
        ]))
    }

    /// Reads Omp's usage record on the blocking pool, unless there is none
    /// or a read is already under way.
    pub(super) fn start_omp_read(&mut self) -> Option<Task<Message>> {
        let omp = &mut self.account_ui.omp;
        if omp.reading {
            return None;
        }
        let database = omp.database.clone()?;
        omp.reading = true;
        Some(cosmic::task::future(async move {
            let history = tokio::task::spawn_blocking(move || omp::read(&database, now_ms()))
                .await
                .unwrap_or_else(|_| {
                    History::Unreadable("Omp's usage record could not be read".into())
                });
            Message::AccountUi(Action::OmpRead(history))
        }))
    }

    /// What a running conversation's CLI reported about the account the
    /// conversation runs on, which its launch names by the home it points
    /// the CLI at.
    ///
    /// Figures refine the reading the account already has and count as a
    /// probe's would, so a busy conversation keeps its account from being
    /// probed at all, and they reach other windows through the cache. An
    /// account with no reading yet - never probed, as while no surface shows
    /// accounts - waits for its probe, and its figures go unrecorded. A
    /// changed login is not a reading of the account; it makes the account
    /// due for a probe.
    pub(in crate::app) fn account_reported(
        &mut self,
        provider: Provider,
        recipe: &LaunchRecipe,
        reports: Vec<(LiveReport, Millis)>,
    ) -> Task<Message> {
        let Some(id) = self.chat_account(provider, recipe) else {
            return Task::none();
        };
        let now = now_ms();
        self.account_ui.now_ms = now;
        let installed = self.account_ui.cli_installed(provider);
        let Some(state) = self.account_ui.account_mut(&id) else {
            return Task::none();
        };
        let effects = state.probe.report(reports, installed, now);
        let save = if effects.save_usage {
            self.save_live(id.clone())
        } else {
            Task::none()
        };
        let probe = if effects.refresh && self.accounts_surface_visible() {
            self.probe_account(&id, Trigger::Focus, now)
                .unwrap_or_else(Task::none)
        } else {
            Task::none()
        };
        // New figures move the verdicts at once; a forecast must not
        // contradict the figure beside it for a tick. The pace follows once
        // the save records the reading.
        Task::batch([save, probe, self.refresh_forecasts()])
    }

    /// Looks up what `account` can choose from now, for a draft about to
    /// choose. The cache answers while its list is recent and came from the
    /// CLI now installed; otherwise the CLI is asked. A device's daemon does
    /// the same with its own cache and CLIs.
    pub(in crate::app) fn read_account_models(&mut self, account: Account) -> Task<Message> {
        let id = account.id();
        let provider = account.provider;
        let now = now_ms();
        if !self.account_ui.uses(provider) || self.account_ui.cli_missing(provider) {
            return Task::none();
        }
        if self
            .account_ui
            .models_failed
            .get(&id)
            .is_some_and(|failed| now.saturating_sub(*failed) < MODELS_RETRY_AFTER)
        {
            return Task::none();
        }
        let device = crate::device::is_remote();
        let cache = self.account_ui.cache.clone();
        if !device && cache.is_none() || !self.account_ui.models_reading.insert(id.clone()) {
            return Task::none();
        }
        cosmic::task::future(async move {
            let listed = if device {
                let id = id.clone();
                tokio::task::spawn_blocking(move || {
                    crate::device_service::request_account_models(&id)
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|listed| listed)
            } else {
                probe::read_models(account, cache).await.map(Some)
            };
            let listed = listed
                .inspect_err(|error| tracing::debug!(%error, "account models not read"))
                .unwrap_or_default();
            Message::AccountUi(Action::ModelsRead(id, provider, listed))
        })
    }

    /// Takes the models a running conversation listed and queues them for
    /// the cache like its figures.
    pub(in crate::app) fn observe_chat_catalog(
        &mut self,
        provider: Provider,
        snapshot: &crate::chat::Snapshot,
    ) -> Task<Message> {
        let now = now_ms();
        let mut catalog = Catalog {
            models: snapshot.models.clone(),
            observed_at: now,
            default_model: None,
            reasoning_defaults: Default::default(),
        };
        if let Some(active) = &snapshot.active_model
            && let Some(effort) = &active.default_reasoning
        {
            catalog
                .reasoning_defaults
                .insert(active.id.clone(), effort.clone());
        }
        let catalog = CatalogObservation {
            catalog,
            reasoning_observed_at: snapshot.reasoning_observed_at.clone(),
            probed: false,
        };
        if catalog.models.is_empty() || !self.account_ui.take_catalog(provider, catalog, now) {
            return Task::none();
        }
        self.refresh_chat_drafts();
        if self.account_ui.cache.is_none() && !crate::device::is_remote() {
            return Task::none();
        }
        self.account_ui.catalogs_unsaved.insert(provider);
        self.schedule_live_save()
    }

    #[cfg(test)]
    pub(in crate::app) fn observe_listed_models(
        &mut self,
        provider: Provider,
        models: Vec<crate::chat::Model>,
        active: Option<&crate::chat::ActiveModel>,
    ) -> Task<Message> {
        self.observe_chat_catalog(
            provider,
            &crate::chat::Snapshot {
                models,
                active_model: active.cloned(),
                ..Default::default()
            },
        )
    }

    /// Queues `id`'s figures for the cache, written a little later together
    /// with whatever else arrives meanwhile.
    pub(super) fn save_live(&mut self, id: AccountId) -> Task<Message> {
        if self.account_ui.cache.is_none() && !crate::device::is_remote() {
            return Task::none();
        }
        self.account_ui.live_unsaved.insert(id);
        self.schedule_live_save()
    }

    pub(super) fn schedule_live_save(&mut self) -> Task<Message> {
        if std::mem::replace(&mut self.account_ui.saving_live, true) {
            return Task::none();
        }
        cosmic::task::future(async {
            tokio::time::sleep(LIVE_SAVE_DELAY).await;
            Message::AccountUi(Action::SaveLive)
        })
    }

    /// Attempt every waiting account: the provider gate admits at most one,
    /// while a throttled or unavailable first row cannot strand its neighbors.
    pub(super) fn probe_queued(&mut self, provider: Provider) -> Task<Message> {
        self.drain_queued_probes(QueuedProbes::Provider(provider))
    }

    pub(super) fn drain_queued_probes(&mut self, scope: QueuedProbes) -> Task<Message> {
        let now = now_ms();
        let queued = self
            .account_ui
            .accounts
            .iter()
            .filter_map(|account| {
                let provider = account.account.provider;
                let trigger = match scope {
                    QueuedProbes::Provider(expected) if provider == expected => account.queued,
                    QueuedProbes::Forced(expected) if expected.is_none_or(|p| provider == p) => {
                        account.queued_forced_check()
                    }
                    _ => None,
                };
                Some((account.id.clone(), trigger?))
            })
            .collect::<Vec<_>>();
        let mut tasks = Vec::new();
        for (id, trigger) in queued {
            if matches!(trigger, Trigger::Focus | Trigger::Tick)
                && let Some(state) = self.account_ui.account_mut(&id)
            {
                state.queued = None;
            }
            if let Some(task) = self.probe_account(&id, trigger, now) {
                tasks.push(task);
            }
        }
        Task::batch(tasks)
    }

    /// A current discovery releases queued explicit checks for the same homes.
    pub(super) fn probe_after_discovery(&mut self) -> Task<Message> {
        let refocused = std::mem::take(&mut self.account_ui.focus_discovery_pending);
        let manual = std::mem::take(&mut self.account_ui.discovery_manual);
        // Its accounts are known now, which a draft restored before them
        // had to wait for.
        let models = self.load_shown_draft_models();
        if manual.is_empty() {
            let probe = self.probe_due_accounts(Trigger::Focus, refocused);
            return if refocused {
                Task::batch([probe, self.refresh_forecasts(), models])
            } else {
                Task::batch([probe, models])
            };
        }
        let now = now_ms();
        self.account_ui.now_ms = now;
        let requested = Task::batch(manual.into_iter().filter_map(|(id, owner)| {
            if self.account_ui.account(&id)?.owner != owner {
                return None;
            }
            self.probe_account(&id, Trigger::Manual, now)
        }));
        Task::batch([
            requested,
            self.drain_queued_probes(QueuedProbes::Forced(None)),
            models,
        ])
    }

    pub(in crate::app) fn update_account_ui(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::ResetStart(id, reset, surface, choose_scope) => {
                self.start_usage_reset(id, reset, surface, choose_scope)
            }
            Action::ResetConfirm(id) => self.confirm_usage_reset(id),
            Action::ResetRecover(id, key) => self.recover_usage_reset(id, key),
            Action::ResetCancel(id) => {
                let asked = self
                    .account_ui
                    .account_mut(&id)
                    .and_then(|state| state.reset.cancel());
                // Back on the control that offered the reset, not nowhere;
                // but a question withdrawn from a pane behind the one in
                // front leaves the keyboard where it is.
                match asked {
                    Some(surface) if self.reset_in_front(&surface) => {
                        iced::widget::operation::focus(resets::reset_control_id(
                            &id, &surface, "start",
                        ))
                        .map(cosmic::Action::App)
                    }
                    _ => Task::none(),
                }
            }
            Action::ResetFinished {
                id,
                owner,
                key,
                result,
            } => self.finish_usage_reset(id, owner, key, result.map(|outcome| *outcome)),
            Action::RemoteHomeReady(provider, result) => match result {
                Ok(created) => {
                    let task = self.begin_account_login(
                        provider,
                        created.key,
                        created.home,
                        created.recipe,
                        None,
                    );
                    self.tell_left_out(created.key, &created.left_out);
                    Task::batch([task, self.reload_registry()])
                }
                // Refused before the home was made, so pressing Add again
                // tries the same thing afresh.
                Err(RequestError::Refused(refusal)) => {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        format!(
                            "{}, so no {} account was added. Try again in a moment.",
                            refusal.cause(),
                            provider.label()
                        ),
                    ));
                    Task::none()
                }
                Err(RequestError::TimedOut(error) | RequestError::Failed(error)) => {
                    self.status = Some(TransientNotice::failure(
                        Raised::Asked,
                        settings_to_correct_first(&error).unwrap_or_else(|| {
                            format!(
                                "Couldn't add the {} account on the device. Try again.",
                                provider.label()
                            )
                        }),
                        error,
                    ));
                    Task::none()
                }
            },
            Action::RemoteLoaded(generation, result) => {
                if generation != self.account_ui.discovery_generation {
                    return Task::none();
                }
                self.account_ui.discovery_running = false;
                let mut snapshot = match result {
                    Ok(snapshot) => *snapshot,
                    Err(error) => {
                        self.account_ui.discovery_failed = true;
                        let requested = !self.account_ui.discovery_manual.is_empty();
                        self.account_ui.discovery_manual.clear();
                        self.account_ui.focus_discovery_pending = false;
                        self.status = Some(TransientNotice::failure(
                            Raised::asked_if(requested),
                            "Couldn't read the device's accounts. Try again.",
                            error,
                        ));
                        return self
                            .settle_resume_unread_accounts()
                            .unwrap_or_else(Task::none);
                    }
                };
                let unsupported = crate::new_agents::unsupported(&snapshot.installed);
                snapshot
                    .installed
                    .extend(unsupported.iter().map(|provider| (*provider, false)));
                self.account_ui.unsupported = unsupported;
                self.account_ui.homes = snapshot.homes;
                self.account_ui.remote_system_homes = snapshot.system_homes;
                let new_agents = snapshot.new_agents;
                self.account_ui.remote_cache_keys = snapshot.cache_keys.clone();
                self.account_ui.set_registry(snapshot.registry.clone());
                self.account_ui.sync_accounts();
                let restored: Vec<_> = self
                    .account_ui
                    .accounts
                    .iter()
                    .filter(|state| !state.account.is_brokered())
                    .map(|state| Restored {
                        id: state.id.clone(),
                        present: snapshot
                            .installed
                            .get(&state.account.provider)
                            .copied()
                            .unwrap_or(false),
                        entry: snapshot
                            .cache_keys
                            .get(&state.id)
                            .and_then(|key| snapshot.entries.get(key).cloned()),
                    })
                    .collect();
                self.account_ui
                    .apply_discovered_presence(&restored, &snapshot.installed, true);
                let account_catalogs = account_catalogs(
                    &snapshot.account_catalogs,
                    self.account_ui.accounts.iter().map(|state| {
                        (
                            state.account.provider,
                            state.id.clone(),
                            snapshot.cache_keys.get(&state.id).map(String::as_str),
                        )
                    }),
                );
                let loaded = self.update_account_ui(Action::Loaded(Box::new(Loaded {
                    generation,
                    account_catalogs,
                    registry: Ok(snapshot.registry),
                    restored,
                    installed: snapshot.installed,
                    catalogs: snapshot.catalogs,
                    provisional: false,
                })));
                // With the accounts in place, so a new chat that moves to
                // the device's defaults picks its account as a new one would.
                let defaults = self.take_device_new_agents(new_agents);
                Task::batch([loaded, defaults])
            }
            Action::RemoteLogin(id, owner, result) => {
                if !self.finish_login_preparation(&id, owner) {
                    return Task::none();
                }
                let recipe = match result {
                    Ok(recipe) => recipe,
                    Err(error) => {
                        self.status = Some(TransientNotice::failure(
                            Raised::Asked,
                            "Couldn't prepare the sign-in on the device. Try again.",
                            error,
                        ));
                        return Task::none();
                    }
                };
                if self.signing_in(&id) {
                    return self.show_running_sign_in(&id);
                }
                self.open_account_sign_in(&id, recipe)
            }
            Action::Clock => {
                self.account_ui.now_ms = now_ms();
                Task::none()
            }
            Action::SignInWorked(card) => self.sign_in_worked(card),
            Action::ReadSignInAgain { id, owner } => self.read_sign_in_again(&id, owner),
            Action::LeaveSignIn(card) => self.leave_sign_in(card),
            Action::SendAgainShown(card) => self.send_again_shown(card),
            Action::Tick => {
                let registry = self.follow_registry();
                let probe = self.probe_accounts(Trigger::Tick);
                Task::batch([registry, probe, self.refresh_forecasts()])
            }
            Action::Forecasted(forecasts) => {
                self.account_ui.forecasting = false;
                self.account_ui.forecasts = forecasts;
                // Figures that landed meanwhile get their own round.
                if std::mem::take(&mut self.account_ui.forecast_again) {
                    self.refresh_forecasts()
                } else {
                    Task::none()
                }
            }
            Action::Loaded(loaded) => {
                let loaded = *loaded;
                let now = now_ms();
                let current_discovery = loaded.generation == self.account_ui.discovery_generation;
                if current_discovery {
                    self.account_ui.discovery_running = false;
                    self.account_ui.installed = loaded.installed;
                    self.account_ui.installed_provisional = loaded.provisional;
                }
                let owners_before = self.account_ui.discovery_owners();
                let was_ready = self.account_ui.registry_ready;
                let mut migration = Task::none();
                let mut recovery = Task::none();
                match loaded.registry {
                    Ok(mut registry) => {
                        let projects = self
                            .sidebar_model
                            .projects
                            .iter()
                            .map(|project| (project.id, project.repository.clone()))
                            .collect::<Vec<_>>();
                        if registry.migrate_project_ids(&projects) {
                            migration = self.save_registry(
                                RegistrySaveOrigin::Background,
                                move |registry| {
                                    registry.migrate_project_ids(&projects);
                                },
                            );
                        }
                        self.account_ui.set_registry(registry);
                        recovery = self.recover_logins();
                    }
                    Err(error) if current_discovery => {
                        let message = if self.account_ui.registry_ready {
                            "Couldn't read your added accounts, so the list may be out of date."
                        } else {
                            "Couldn't read your added accounts, so they aren't listed yet."
                        };
                        self.status =
                            Some(TransientNotice::failure(Raised::Background, message, error));
                        if let Some(settled) = self.settle_resume_unread_accounts() {
                            recovery = settled;
                        }
                    }
                    Err(_) => {}
                }
                if current_discovery {
                    self.account_ui.restore(loaded.restored);
                }
                for (provider, catalog) in loaded.catalogs {
                    self.account_ui.take_catalog(provider, catalog, now);
                }
                for (provider, catalogs) in loaded.account_catalogs {
                    for (account, catalog) in catalogs {
                        self.account_ui
                            .take_account_catalog(&account, provider, catalog, now);
                    }
                }
                self.refresh_chat_drafts();
                let drafts = self.move_drafts_off_unusable_providers();
                let changed = owners_before != self.account_ui.discovery_owners();
                let follow_up = if (current_discovery && loaded.provisional) || changed {
                    self.locate_accounts()
                } else if current_discovery {
                    self.probe_after_discovery()
                } else if !was_ready {
                    // A newer discovery may already have answered while
                    // policy was unknown, so first readiness releases probes.
                    self.probe_accounts(Trigger::Focus)
                } else {
                    Task::none()
                };
                Task::batch([
                    follow_up,
                    migration,
                    recovery,
                    drafts,
                    self.refresh_forecasts(),
                ])
            }
            Action::Located {
                generation,
                owners,
                restored,
                installed,
            } => {
                if generation != self.account_ui.discovery_generation {
                    // A newer discovery is in flight and drains manual intent.
                    return Task::none();
                }
                self.account_ui.discovery_running = false;
                if owners != self.account_ui.discovery_owners() {
                    // Accounts changed while this ran, so its result may
                    // describe a removed or replaced row. Ask again rather than
                    // dropping a Try again still waiting on this discovery.
                    return self.locate_accounts();
                }
                self.account_ui
                    .apply_discovered_presence(&restored, &installed, false);
                self.account_ui.installed = installed;
                self.account_ui.installed_provisional = false;
                self.account_ui.restore(restored);
                // With presence settled, so a moved draft picks its account
                // as a new one would.
                let drafts = self.move_drafts_off_unusable_providers();
                Task::batch([self.probe_after_discovery(), drafts])
            }
            Action::ModelsRead(id, provider, listed) => {
                self.account_ui.models_reading.remove(&id);
                let now = now_ms();
                let Some(catalog) = listed else {
                    self.account_ui.models_failed.insert(id, now);
                    return Task::none();
                };
                self.account_ui.models_failed.remove(&id);
                if self
                    .account_ui
                    .take_account_catalog(&id, provider, catalog, now)
                {
                    self.refresh_chat_drafts();
                }
                Task::none()
            }
            Action::ProbeFinished(reply) => {
                let probed = self.account_probed(reply);
                // An answer can say that a new conversation's agent is signed
                // out, or that another is ready.
                let drafts = self.move_drafts_off_unusable_providers();
                Task::batch([probed, drafts, self.refresh_forecasts()])
            }
            Action::OmpRead(history) => {
                let now = now_ms();
                self.account_ui.now_ms = now;
                self.account_ui.take_history(history, now);
                Task::none()
            }
            Action::Refresh(id) => {
                let Some(state) = self.account_ui.account(&id) else {
                    return Task::none();
                };
                if !state.account.is_brokered() || crate::device::is_remote() {
                    return self.locate_accounts_for(Some((id, state.owner)));
                }
                let now = now_ms();
                self.account_ui.now_ms = now;
                self.probe_account(&id, Trigger::Manual, now)
                    .unwrap_or_else(Task::none)
            }
            Action::LimitReady {
                id,
                owner,
                generation,
            } => {
                let current = self.account_ui.account_mut(&id).is_some_and(|state| {
                    if state.owner != owner
                        || state.limit_wake.map(|(pending, _)| pending) != Some(generation)
                        || state.queued != Some(Trigger::Limit)
                    {
                        return false;
                    }
                    state.limit_wake = None;
                    true
                });
                if current {
                    self.probe_account(&id, Trigger::Limit, now_ms())
                        .unwrap_or_else(Task::none)
                } else {
                    Task::none()
                }
            }
            Action::ManualReady => {
                self.account_ui.now_ms = now_ms();
                self.drain_queued_probes(QueuedProbes::Forced(None))
            }
            Action::SaveLive => {
                self.account_ui.saving_live = false;
                let entries = self.account_ui.take_live_entries();
                let catalogs = self.account_ui.take_live_catalogs();
                if crate::device::is_remote() {
                    return cosmic::iced::Task::future(async move {
                        let _ = tokio::task::spawn_blocking(move || {
                            let reports = serde_json::to_value((entries, catalogs))
                                .map_err(|error| error.to_string())?;
                            crate::device_service::request(
                                crate::device_service::Operation::AccountsCache { reports },
                            )
                        })
                        .await;
                    })
                    .discard();
                }
                let Some(cache) = self
                    .account_ui
                    .cache
                    .clone()
                    .filter(|_| !entries.is_empty() || !catalogs.is_empty())
                else {
                    return Task::none();
                };
                let stored = cosmic::iced::Task::future(async move {
                    let _ =
                        tokio::task::spawn_blocking(move || store_live(&cache, entries, catalogs))
                            .await;
                })
                .discard();
                // The history now holds the readings: their pace follows.
                stored.chain(self.refresh_forecasts())
            }
            Action::Escape(opener) => {
                self.input_focus.escape_answered = true;
                self.escape_account_popup(opener)
            }
            Action::Dismiss(opener) => {
                let opened_for = self
                    .popup_opened_for()
                    .filter(|_| self.accounts_popup_is_open());
                let open = self.close_account_popover()
                    | std::mem::take(&mut self.account_ui.table.add_menu)
                    | self.account_ui.table.menu.take().is_some()
                    | self.account_ui.table.provider_menu.take().is_some();
                self.account_ui.table.confirm_remove = None;
                if !open {
                    return Task::none();
                }
                self.leave_popup(opened_for, opener)
            }
            Action::Popover(id) => {
                let shown = self.account_popover().map(|account| account.id.clone());
                let opening = id
                    .filter(|id| shown.as_ref() != Some(id))
                    .filter(|_| self.settings.show_status_bar && !self.modal_is_open())
                    .and_then(|id| {
                        let account = self.account_ui.account(&id)?;
                        // Open, it stays beside the control it opened from
                        // wherever that lists the account.
                        let scope = self
                            .accounts_popup_scope()
                            .filter(|scope| {
                                self.scope_accounts(*scope)
                                    .iter()
                                    .any(|listed| listed.id == id)
                            })
                            .unwrap_or_else(|| self.bar_scope_of(account));
                        Some((id, scope))
                    });
                let Some((id, scope)) = opening else {
                    self.close_account_popover();
                    return Task::none();
                };
                self.account_ui.popover = Some(id.clone());
                self.account_ui.popover_bar_choices = false;
                // Already open on the list, it moves the keyboard to the
                // details that took the list's place.
                let open = self.open_chrome_popup(chrome_ui::Popup::Accounts(scope));
                let now = now_ms();
                self.account_ui.now_ms = now;
                // Opening the popover is the reader looking at the figures.
                let probe = self
                    .probe_account(&id, Trigger::Focus, now)
                    .unwrap_or_else(Task::none);
                Task::batch([open, probe, self.refresh_forecasts()])
            }
            Action::AccountList(scope) => {
                if !self.settings.show_status_bar || self.modal_is_open() {
                    return Task::none();
                }
                self.account_ui.popover = None;
                self.account_ui.popover_bar_choices = false;
                let open = self.open_chrome_popup(chrome_ui::Popup::Accounts(scope));
                let probe = self.probe_accounts(Trigger::Focus);
                // It says where new chats start, which `cagents account` may
                // have changed since the last tick.
                let registry = self.follow_registry();
                Task::batch([open, registry, probe, self.refresh_forecasts()])
            }
            Action::PreviewRow { id, key, included } => {
                let Some(account) = self.account_ui.account(&id) else {
                    return Task::none();
                };
                let Some(snapshot) = account.usage().snapshot.as_ref() else {
                    return Task::none();
                };
                let provider = account.account.provider;
                let known = key == "credits" && snapshot.credits.is_some()
                    || snapshot
                        .windows
                        .iter()
                        .any(|window| preview_window_key(provider, window) == key);
                if !known {
                    return Task::none();
                }
                let default_row = default_preview_row(provider, snapshot, self.account_ui.now_ms);
                let rows = self
                    .settings
                    .usage_preview_rows
                    .entry(provider.executable().to_owned())
                    .or_insert_with(|| default_row.into_iter().collect());
                rows.retain(|row| row != &key);
                if included {
                    rows.push(key);
                }
                self.save_settings_task(false)
            }
            Action::ToggleBarChoices => {
                self.account_ui.popover_bar_choices = !self.account_ui.popover_bar_choices;
                Task::none()
            }
            Action::OpenAddMenu => {
                // Keep the Quick Chat draft, but uncover the Accounts toolbar.
                let open = self.leave_quick_chat_for(Self::open_accounts_at_top);
                if self.account_ui.can_add_account() && self.accounts_pane_on_screen() {
                    return Task::batch([open, self.update_account_ui(Action::AddMenu(true))]);
                }
                open
            }
            Action::OpenPane => {
                self.close_account_popover();
                self.dismiss_chat_picker();
                let open = self.open_utility_card(CardKind::Accounts);
                let changed = self.accounts_surface_changed();
                // That already finds the accounts again: the pane coming
                // into view is not a second reason to.
                self.refresh_ui.shown_accounts = self.accounts_pane_on_screen();
                Task::batch([open, changed, self.refresh_forecasts()])
            }
            Action::UseReportedLogin {
                id,
                owner,
                identity,
                expected,
            } => {
                let expected = *expected;
                let Some(state) = self.account_ui.account(&id) else {
                    return Task::none();
                };
                if state.owner != owner
                    || state.usage().identity.as_ref() != Some(&identity)
                    || state.account.registry_key() != Some(expected.key)
                    || self.account_ui.registry.find(expected.key) != Some(&expected)
                    || !expected.conflicts_with(&identity)
                {
                    return Task::none();
                }
                self.save_registry(RegistrySaveOrigin::Requested, move |registry| {
                    adopt_reported_login(registry, &expected, &identity)
                })
            }
            Action::SignIn(id) => self.sign_in(id, false),
            Action::SignInWithCode(id) => self.sign_in(id, true),
            Action::LoginReady {
                owner,
                id,
                provider,
                device,
                program,
            } => {
                // Asked for in the browser, which turned out to be taken.
                let code_instead = device && self.account_ui.preparing_browser_login == Some(owner);
                if !self.finish_login_preparation(&id, owner) {
                    return Task::none();
                }
                let opened = self.open_login_prepared(&id, provider, device, program);
                if code_instead && self.status.is_none() {
                    self.status = Some(code_instead_notice());
                }
                opened
            }
            Action::RegistryLoaded(result) => {
                if let Ok(mut registry) = result {
                    let projects = self
                        .sidebar_model
                        .projects
                        .iter()
                        .map(|project| (project.id, project.repository.clone()))
                        .collect::<Vec<_>>();
                    let migrate = registry.migrate_project_ids(&projects);
                    let before: Vec<_> = self
                        .account_ui
                        .accounts
                        .iter()
                        .map(|state| state.account.clone())
                        .collect();
                    let was_ready = self.account_ui.registry_ready;
                    self.account_ui.set_registry(*registry);
                    for id in std::mem::take(&mut self.account_ui.login_changes_unconfirmed) {
                        self.report_login_change(&id);
                    }
                    let changed = self
                        .account_ui
                        .accounts
                        .iter()
                        .map(|state| &state.account)
                        .ne(before.iter());
                    // Changed accounts are rediscovered before they are asked;
                    // otherwise the first authoritative registry releases the
                    // automatic probes that waited for its default policy.
                    let probe = if changed {
                        self.locate_accounts()
                    } else if !was_ready {
                        self.probe_accounts(Trigger::Focus)
                    } else {
                        Task::none()
                    };
                    let save = if migrate {
                        self.save_registry(RegistrySaveOrigin::Background, move |registry| {
                            registry.migrate_project_ids(&projects);
                        })
                    } else {
                        Task::none()
                    };
                    return Task::batch([probe, save]);
                }
                // Unconfirmable: report against the registry as last read.
                for id in std::mem::take(&mut self.account_ui.login_changes_unconfirmed) {
                    self.report_login_change(&id);
                }
                Task::none()
            }
            Action::Saved { origin, result } => {
                let raised = Raised::asked_if(matches!(origin, RegistrySaveOrigin::Requested));
                match result {
                    Ok(registry) => self.account_ui.set_registry(*registry),
                    // Refused before anything was saved: the accounts still
                    // show what the device has, and the same change can be
                    // made again.
                    Err(RequestError::Refused(refusal)) => {
                        self.status = Some(TransientNotice::warning(
                            raised,
                            format!(
                                "{}, so the change to your accounts was not saved. Try again in a moment.",
                                refusal.cause()
                            ),
                        ));
                    }
                    Err(RequestError::TimedOut(error) | RequestError::Failed(error)) => {
                        self.status = Some(TransientNotice::failure(
                            raised,
                            "Couldn't save the change to your accounts. Try again.",
                            error,
                        ));
                    }
                }
                Task::none()
            }
            Action::Add { provider, device } => self.add_account(provider, device),
            Action::UseCodeForBlockedLogin(key) => self.use_code_for_blocked_login(key),
            Action::UseCodeInstead(key) => self.use_code_instead(key),
            Action::LinkStart => {
                self.account_ui.table.add_menu = false;
                // The form is busy with the folder it was given last.
                if self.account_ui.table.linking {
                    return crate::ui_controls::return_focus(table::add_id())
                        .map(cosmic::Action::App);
                }
                self.account_ui.table.link = Some(table::Link::default());
                Task::batch([
                    widget::text_input::focus(table::link_id()),
                    self.look_for_unused_folders(),
                ])
            }
            Action::LinkFolders(found) => {
                let found: Vec<_> = found
                    .into_iter()
                    .filter(|(provider, _)| self.account_ui.uses(*provider))
                    .collect();
                if let Some(link) = &mut self.account_ui.table.link {
                    link.found = found;
                }
                Task::none()
            }
            Action::LinkFound(provider, path) => {
                // The path is typed text elsewhere, and saved as such.
                let Some(path) = path.to_str().map(str::to_owned) else {
                    return Task::none();
                };
                if !self.account_ui.table.linking
                    && let Some(link) = &mut self.account_ui.table.link
                {
                    link.path = path;
                    link.provider = Some(provider);
                    return self.link_account_home();
                }
                Task::none()
            }
            Action::LinkBrowse => {
                if self.account_ui.table.linking || self.account_ui.table.link.is_none() {
                    return Task::none();
                }
                cosmic::task::future(async {
                    let chosen =
                        crate::app::project_ui::pick_folder("Choose an account's folder", None)
                            .await;
                    Message::AccountUi(Action::LinkBrowsed(chosen))
                })
            }
            Action::LinkBrowsed(result) => {
                match result {
                    Ok(Some(path)) => {
                        return match path.to_str() {
                            Some(path) => {
                                self.update_account_ui(Action::LinkInput(path.to_owned()))
                            }
                            None => Task::none(),
                        };
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.status = Some(
                            TransientNotice::failure(
                                Raised::Asked,
                                "Couldn't open the folder picker. Type the path instead.",
                                error,
                            )
                            .with_key(NoticeKey::AccountLink),
                        );
                    }
                }
                Task::none()
            }
            Action::LinkTold { path, result } => self.link_told(&path, result),
            Action::LinkAgent(provider) => {
                if !self.account_ui.table.linking
                    && let Some(link) = &mut self.account_ui.table.link
                    && link.ask
                {
                    link.provider = Some(provider);
                    return self.link_account_home();
                }
                Task::none()
            }
            Action::RelinkAntigravityHome(path) => {
                if self.account_ui.table.linking {
                    return self.update_account_ui(Action::OpenPane);
                }
                self.account_ui.table.close_popups();
                self.account_ui.table.link = Some(table::Link {
                    path,
                    provider: Some(Provider::Antigravity),
                    ..table::Link::default()
                });
                // Set up the form first so opening Accounts focuses its input.
                self.open_accounts_at_top()
            }
            Action::LinkInput(path) => {
                if !self.account_ui.table.linking
                    && let Some(link) = &mut self.account_ui.table.link
                    && link.path != path
                {
                    // Another folder may be another agent's.
                    link.path = path;
                    link.provider = None;
                    link.ask = false;
                }
                Task::none()
            }
            Action::LinkCommit => self.link_account_home(),
            Action::LinkCancel => match self.cancel_account_link() {
                Some(opener) => crate::ui_controls::return_focus(opener).map(cosmic::Action::App),
                None => Task::none(),
            },
            Action::LinkReady { key, result } => {
                let result = result.map(|registry| *registry);
                self.account_ui.table.linking = false;
                match result {
                    Ok(registry) => {
                        // A repeated link returns the registration the reader
                        // already sees. A restored archive was hidden, so it
                        // reads as added.
                        let recovered = self.account_ui.registry.find(key).is_some()
                            && !self.account_ui.registry.is_archived(key);
                        self.account_ui.set_registry(registry);
                        self.account_ui.table.link = None;
                        self.status = Some(
                            TransientNotice::success(
                                Raised::Asked,
                                if recovered {
                                    "That folder is already added."
                                } else {
                                    "The folder was added as an account."
                                },
                            )
                            .with_key(NoticeKey::AccountLink),
                        );
                        let id = self
                            .account_ui
                            .accounts
                            .iter()
                            .find(|state| state.account.registry_key() == Some(key))
                            .map(|state| state.id.clone());
                        let probe = id
                            .and_then(|id| self.probe_account(&id, Trigger::Manual, now_ms()))
                            .unwrap_or_else(Task::none);
                        if crate::interaction::pointer_pressed_last() {
                            return probe;
                        }
                        // The keyboard was left in the form, unless it has
                        // moved on while the home was read.
                        let focus = workspace_widget::focus_if_unheld(table::add_id())
                            .map(cosmic::Action::App);
                        Task::batch([probe, focus])
                    }
                    // Refused before anything was read or added; the form
                    // stays open to add it again.
                    Err(RequestError::Refused(refusal)) => {
                        self.status = Some(
                            TransientNotice::warning(
                                Raised::Asked,
                                format!(
                                    "{}, so the folder was not added. Try again in a moment.",
                                    refusal.cause()
                                ),
                            )
                            .with_key(NoticeKey::AccountLink),
                        );
                        Task::none()
                    }
                    Err(RequestError::TimedOut(error) | RequestError::Failed(error)) => {
                        self.status = Some(
                            TransientNotice::error(Raised::Asked, "Couldn't add that folder.")
                                .with_details(self.account_ui.address_display.text(&error))
                                .with_key(NoticeKey::AccountLink),
                        );
                        Task::none()
                    }
                }
            }
            Action::HomeReady {
                provider,
                device,
                recovery,
                left_out,
                code_instead,
                result,
            } => {
                let key = result.as_ref().ok().map(|(key, ..)| *key);
                if code_instead {
                    self.account_ui.browser_preparing = false;
                }
                let task =
                    self.open_account_login(provider, device || code_instead, recovery, result);
                if code_instead && self.status.is_none() {
                    self.status = Some(code_instead_notice());
                }
                if let Some(key) = key {
                    self.tell_left_out(key, &left_out);
                }
                task
            }
            Action::LoginLeftOut { key, left_out } => {
                self.tell_left_out(key, &left_out);
                Task::none()
            }
            Action::LoginTick => self.check_logins(),
            Action::CheckLogin(key) => {
                let Some(login) = self.account_ui.logins.iter_mut().find(|login| {
                    login.key == key
                        && matches!(
                            login.phase,
                            LoginPhase::Unconfirmed | LoginPhase::SaveFailed
                        )
                }) else {
                    return Task::none();
                };
                login.wait_again();
                // In place of the report that asked for this. Whatever comes
                // of the check replaces or withdraws it.
                self.status = Some(TransientNotice::progress(
                    Raised::Asked,
                    NoticeKey::SignIn(key),
                    "Checking which account signed in…",
                ));
                self.verify_login(key)
            }
            Action::LoginRefusedBusy(key) => {
                if let Some(login) = self
                    .account_ui
                    .logins
                    .iter_mut()
                    .find(|login| login.key == key)
                    && login.phase == LoginPhase::Verifying
                {
                    login.phase = LoginPhase::Waiting;
                    login.after_busy = true;
                    login.next_check = now_ms() + LOGIN_REFUSED_RETRY;
                }
                Task::none()
            }
            Action::LoginDuplicateRefused {
                key,
                existing,
                refusal,
            } => {
                let Some(index) = self
                    .account_ui
                    .logins
                    .iter()
                    .position(|login| login.key == key && login.phase == LoginPhase::Settling)
                else {
                    return Task::none();
                };
                self.account_ui.logins[index].duplicate_of = Some(existing);
                self.login_refused(index, refusal);
                Task::none()
            }
            Action::LoginCallbackBlocked(key) => {
                let Some(index) = self
                    .account_ui
                    .logins
                    .iter()
                    .position(|login| login.key == key && login.phase == LoginPhase::Verifying)
                else {
                    return Task::none();
                };
                if self.sign_in_started_over(&self.account_ui.logins[index]) {
                    self.account_ui.logins[index].wait_again();
                } else {
                    self.account_ui.logins[index].phase = LoginPhase::CallbackBlocked;
                }
                self.resolve_notice(NoticeKey::SignIn(key));
                Task::none()
            }
            Action::LoginsEnded(result) => {
                self.account_ui.asking_host = false;
                match result {
                    Ok(mut ended) => {
                        // A sign-in settled, being asked, or restarted in
                        // another terminal while the daemon was answering has
                        // moved on from the terminal the answer is about.
                        ended.retain(|(key, terminal)| {
                            self.account_ui.logins.iter().any(|login| {
                                login.key == *key
                                    && login.phase == LoginPhase::Waiting
                                    && self
                                        .sign_in_card(login.provider, &login.home)
                                        .and_then(|card| sign_in_terminal(self.card_state(card)))
                                        .is_none_or(|current| current == *terminal)
                            })
                        });
                        Task::batch(
                            ended
                                .into_iter()
                                .map(|(key, _)| self.verify_login(key))
                                .collect::<Vec<_>>(),
                        )
                    }
                    // The next tick asks again.
                    Err(error) => {
                        tracing::debug!(%error, "the background service could not say which sign-ins ended");
                        Task::none()
                    }
                }
            }
            Action::OffstripClosed {
                card,
                requested,
                source,
                result,
            } => {
                let source = *source;
                // The card may have been retried while this close was in flight.
                // Neither its result nor its error belongs to the replacement.
                if !offstrip_close_matches(self.card_state(card), &source) {
                    return Task::none();
                }
                match result {
                    // With its original card gone, the sign-in counts as ended.
                    Ok(()) => Task::batch([self.retire_offstrip_card(card), self.check_logins()]),
                    Err(error) => {
                        self.status = Some(TransientNotice::failure(
                            Raised::asked_if(requested),
                            "Couldn't stop the sign-in. Try again.",
                            error,
                        ));
                        Task::none()
                    }
                }
            }
            Action::LoginVerified { key, outcome } => self.login_verified(key, outcome),
            Action::LoginSettled { key, result } => {
                self.login_settled(key, result.map(|settled| *settled))
            }
            Action::CancelLogin(key) => {
                let Some(index) = self
                    .account_ui
                    .logins
                    .iter()
                    .position(|login| login.key == key)
                else {
                    return Task::none();
                };
                let phase = self.account_ui.logins[index].phase;
                if phase.can_dismiss_blocked() || phase == LoginPhase::DiscardFailed {
                    // Invalidate any preparation before the discard runs.
                    if let LoginPhase::PreparingCode(request) = phase {
                        self.account_ui
                            .cancelled_code_preparations
                            .insert(BlockedCodeRecovery {
                                login: key,
                                request,
                            });
                    }
                    let login = &mut self.account_ui.logins[index];
                    let provider = login.provider;
                    login.phase = LoginPhase::Discarding;
                    login.discard_failures = 0;
                    return self.discard_home(key, provider);
                }
                if matches!(phase, LoginPhase::Unconfirmed | LoginPhase::SaveFailed) {
                    // Someone may well have signed in, so the pending entry
                    // stays for a later start to ask about.
                    let login = self.account_ui.logins.remove(index);
                    self.resolve_notice(NoticeKey::SignIn(key));
                    return self.close_settled_sign_in(login.provider, &login.home);
                }
                if !matches!(phase, LoginPhase::Waiting | LoginPhase::Unfinished) {
                    return Task::none();
                }
                let login = &self.account_ui.logins[index];
                match self.sign_in_card(login.provider, &login.home) {
                    // Closing the terminal ends the login; the next check
                    // settles its pending registration and retains the home.
                    // Cancelling is the answer to whether to stop the child.
                    Some(card) if self.workspace.order().any(|id| id == card) => {
                        self.close_card_unasked(card)
                    }
                    // Its strip is not on screen, so there is no card close
                    // to run: the daemon stops the login and the card is
                    // retired, which the next check takes as the end.
                    Some(card) => self.close_offstrip_sign_in(card, true),
                    None => self.check_logins(),
                }
            }
            Action::SetAutomatic(provider) => self
                .save_registry(RegistrySaveOrigin::Requested, move |registry| {
                    registry.set_automatic(provider)
                }),
            Action::SetDefault(id) => {
                self.account_ui.table.close_popups();
                let Some(account) = self.account_to_start_on(&id) else {
                    return Task::none();
                };
                self.save_registry(RegistrySaveOrigin::Requested, move |registry| {
                    registry.set_default(&account)
                })
            }
            Action::SetProjectDefault(project, id) => {
                self.account_ui.table.close_popups();
                let Some(repository) = self
                    .sidebar_model
                    .project(project)
                    .map(|row| row.repository.clone())
                else {
                    return Task::none();
                };
                let Some(account) = self.account_to_start_on(&id) else {
                    return Task::none();
                };
                self.save_registry(RegistrySaveOrigin::Requested, move |registry| {
                    registry.set_project_default(&repository, &account)
                })
            }
            Action::ClearProjectDefault(project, provider) => {
                self.account_ui.table.close_popups();
                let Some(repository) = self
                    .sidebar_model
                    .project(project)
                    .map(|row| row.repository.clone())
                else {
                    return Task::none();
                };
                self.save_registry(RegistrySaveOrigin::Requested, move |registry| {
                    registry.clear_project_default(&repository, provider)
                })
            }
            Action::Rename(id) => {
                self.account_ui.table.menu = None;
                let Some(state) = self
                    .account_ui
                    .account(&id)
                    // Omp names its own accounts.
                    .filter(|state| !state.account.is_brokered())
                else {
                    return Task::none();
                };
                let current = self
                    .account_ui
                    .registry
                    .label(&state.account)
                    .map(str::to_owned)
                    .unwrap_or_default();
                self.account_ui.table.rename = Some((id, current));
                iced::widget::operation::focus(table::rename_id()).map(cosmic::Action::App)
            }
            Action::RenameInput(text) => {
                if let Some((_, draft)) = self.account_ui.table.rename.as_mut() {
                    *draft = text.chars().take(account::LABEL_LIMIT * 2).collect();
                }
                Task::none()
            }
            Action::Install(provider) => self.install_agent(provider),
            Action::Installed(card) => self.leave_install(card),
            Action::RenameCommit => {
                // The field stays, with what was typed, and says why.
                if let Some((id, draft)) = &self.account_ui.table.rename
                    && self.account_ui.name_taken(id, draft)
                {
                    return iced::widget::operation::focus(table::rename_id())
                        .map(cosmic::Action::App);
                }
                let Some((id, draft)) = self.account_ui.table.rename.take() else {
                    return Task::none();
                };
                let Some(account) = self
                    .account_ui
                    .account(&id)
                    .map(|state| state.account.clone())
                else {
                    return Task::none();
                };
                let focus = crate::ui_controls::return_focus(table::menu_id(&id));
                let save = self.save_registry(RegistrySaveOrigin::Requested, move |registry| {
                    registry.set_label(&account, Some(draft.clone()))
                });
                Task::batch([save, focus.map(cosmic::Action::App)])
            }
            Action::RenameCancel => match self.cancel_account_rename() {
                Some(opener) => crate::ui_controls::return_focus(opener).map(cosmic::Action::App),
                None => Task::none(),
            },
            Action::Remove(id) => {
                if self
                    .account_ui
                    .account(&id)
                    .is_some_and(|state| state.account.registry_key().is_some())
                {
                    self.account_ui.table.confirm_in_use = self.cards_on_account(&id);
                    self.account_ui.table.menu = Some(id.clone());
                    self.account_ui.table.confirm_remove = Some(id.clone());
                    let removable = self
                        .account_ui
                        .account(&id)
                        .is_some_and(|state| state.account.can_forget());
                    // One that is archived first has its chats counted.
                    let focus = iced::widget::operation::focus(
                        dialog_ui::Question::ForgetHome.initial_focus_if(
                            removable,
                            table::forget_cancel_id(&id),
                            table::forget_confirm_id(&id),
                        ),
                    )
                    .map(cosmic::Action::App);
                    return Task::batch([focus, self.count_saved_chats(id)]);
                }
                Task::none()
            }
            Action::RemoveCancel => match self.account_ui.table.confirm_remove.take() {
                // Back in the menu, on the item that asked.
                Some(id) => iced::widget::operation::focus(table::forget_item_id(&id))
                    .map(cosmic::Action::App),
                None => Task::none(),
            },
            Action::RemovalPlanned { id, result } => {
                let table = &mut self.account_ui.table;
                if table.confirm_remove.as_ref() == Some(&id) {
                    table.confirm_chats = match result {
                        Ok(plan) => table::SavedChats::Counted(plan.conversations),
                        Err(error) => {
                            tracing::warn!(%error, "couldn't count an account's saved chats");
                            table::SavedChats::Unavailable(error.to_string())
                        }
                    };
                }
                Task::none()
            }
            Action::RemoveCopyTo(target) => {
                self.account_ui.table.confirm_copy_to = target;
                Task::none()
            }
            Action::RemoveConfirm(id) => {
                if self
                    .account_ui
                    .account(&id)
                    .is_some_and(|state| state.account.can_archive())
                {
                    self.archive_account(id)
                } else {
                    self.remove_account(id)
                }
            }
            Action::Archived {
                id,
                copied_to,
                result,
            } => {
                self.account_ui.removing.remove(&id);
                let name = self.account_ui.account(&id).map_or_else(
                    || "The account".to_owned(),
                    |state| self.account_ui.display_name(state),
                );
                let notice = match result {
                    Ok(archived) => {
                        let copied = match (archived.moved, copied_to) {
                            (0, _) | (_, None) => String::new(),
                            (count, Some(target)) => format!(
                                " {} now also on {target}.",
                                if count == 1 {
                                    "Its saved chat is".to_owned()
                                } else {
                                    format!("Its {count} saved chats are")
                                }
                            ),
                        };
                        match archived.left_out_summary() {
                            Some(left_out) => TransientNotice::warning(
                                Raised::Asked,
                                format!("{name} is signed out and in Archived.{copied} {left_out}"),
                            ),
                            None => TransientNotice::success(
                                Raised::Asked,
                                format!("{name} is signed out and in Archived.{copied}"),
                            ),
                        }
                    }
                    Err(RequestError::Refused(refusal)) => TransientNotice::warning(
                        Raised::Asked,
                        format!(
                            "{}, so {name} was not removed. Try again in a moment.",
                            refusal.cause()
                        ),
                    ),
                    // A very long chat copy can outlast the window's reply
                    // timeout while the daemon keeps running and finishes it.
                    Err(RequestError::TimedOut(error)) => TransientNotice::warning(
                        Raised::Asked,
                        match copied_to {
                            Some(target) => format!(
                                "Removing {name} and copying its chats to {target} is taking longer than expected and is still running in the background. Check Accounts again in a moment."
                            ),
                            None => format!(
                                "Removing {name} is taking longer than expected and is still running in the background. Check Accounts again in a moment."
                            ),
                        },
                    )
                    .with_details(error),
                    // It may be archived with its sign-out unfinished, which
                    // the list read again below shows.
                    Err(RequestError::Failed(error)) => TransientNotice::failure(
                        Raised::Asked,
                        format!("Couldn't finish removing {name}."),
                        error,
                    ),
                };
                self.status = Some(notice.with_key(NoticeKey::AccountRemove(id)));
                self.reload_registry()
            }
            Action::ArchiveDuplicate(id) => {
                let Some((key, retained)) = self.account_ui.account(&id).and_then(|account| {
                    Some((
                        account.account.registry_key()?,
                        self.account_ui.duplicate_to_keep(account)?.account.clone(),
                    ))
                }) else {
                    return Task::none();
                };
                self.account_ui.table.close_popups();
                let expected = self.account_ui.registry.find(key).cloned();
                let expected_retained = retained
                    .registry_key()
                    .and_then(|key| self.account_ui.registry.find(key))
                    .cloned();
                self.save_registry(RegistrySaveOrigin::Requested, move |registry| {
                    if registry.find(key) == expected.as_ref()
                        && retained.registry_key().and_then(|key| registry.find(key))
                            == expected_retained.as_ref()
                    {
                        registry.archive_duplicate(key, &retained);
                    }
                })
            }
            Action::ShowArchived(shown) => {
                self.account_ui.table.archived = shown;
                Task::none()
            }
            Action::Unarchive(id) => {
                let state = &self.account_ui;
                let Some((account, key)) = state
                    .account(&id)
                    .and_then(|account| Some((account, account.account.registry_key()?)))
                else {
                    return Task::none();
                };
                if let Some(twin) = state.restored_twin(account) {
                    let message = format!(
                        "{} stays archived. {} already uses the same files.",
                        state.display_name(account),
                        state.referred_name(twin)
                    );
                    self.status = Some(TransientNotice::warning(Raised::Asked, message));
                    return Task::none();
                }
                let expected = state.registry.find(key).cloned();
                self.save_registry(RegistrySaveOrigin::Requested, move |registry| {
                    // Nothing to do where another window already restored or
                    // removed it.
                    if registry.find(key) == expected.as_ref() {
                        registry.unarchive(key);
                    }
                })
            }
            Action::Removed { id, result } => {
                let result = result.map(|removed| *removed);
                self.account_ui.removing.remove(&id);
                let account = self.account_ui.account(&id);
                let name = account.map(|state| self.account_ui.display_name(state));
                let provider = account.map(|state| state.account.provider);
                let key = NoticeKey::AccountRemove(id.clone());
                let notice = match result {
                    Ok((registry, left_behind)) => {
                        self.account_ui.table.neighbour = table::neighbour(&self.account_ui, &id);
                        self.account_ui.set_registry(registry);
                        // It is forgotten; only what it left behind went
                        // wrong. A clean removal withdraws what an earlier
                        // attempt said.
                        left_behind.map(|error| {
                            TransientNotice::failure(
                                Raised::Asked,
                                "The account was removed, but some of its files were left behind.",
                                error,
                            )
                        })
                    }
                    // Refused before anything was admitted, so the account
                    // is still listed and still works.
                    Err(RequestError::Refused(refusal)) => Some(TransientNotice::warning(
                        Raised::Asked,
                        format!(
                            "{}, so {} was not removed. Try again in a moment.",
                            refusal.cause(),
                            name.as_deref().unwrap_or("the account")
                        ),
                    )),
                    // Nothing came back to say what changed, so the account
                    // stays as last listed.
                    Err(RequestError::TimedOut(error) | RequestError::Failed(error)) => {
                        Some(TransientNotice::failure(
                            Raised::Asked,
                            format!(
                                "Couldn't remove {}. Try again.",
                                name.as_deref().unwrap_or("the account")
                            ),
                            error,
                        ))
                    }
                };
                match notice {
                    Some(notice) => self.status = Some(notice.with_key(key)),
                    None => self.resolve_notice(key),
                }
                // A reply kept by the forgotten row can no longer release
                // the provider's next check, even if it arrives later.
                provider
                    .filter(|_| self.account_ui.account(&id).is_none())
                    .map_or_else(Task::none, |provider| {
                        self.drain_queued_probes(QueuedProbes::Forced(Some(provider)))
                    })
            }
            Action::Menu(id) => {
                let id = id.filter(|id| self.account_ui.table.menu.as_ref() != Some(id));
                self.account_ui.table.menu = id.clone();
                self.account_ui.table.provider_menu = None;
                self.account_ui.table.confirm_remove = None;
                self.account_ui.table.confirm_shared = None;
                self.account_ui.table.own_settings = None;
                self.account_ui.table.add_menu = false;
                self.account_ui.table.neighbour = None;
                let read = id.map_or_else(Task::none, |id| {
                    self.ask_own_settings(id.clone(), None, false, move |result| {
                        Action::OwnSettingsRead { id, result }
                    })
                });
                Task::batch([self.account_menu_focus(), read])
            }
            Action::OwnSettingsRead { id, result } => {
                let settings = result.unwrap_or_else(|error| {
                    tracing::warn!(%error, "couldn't read whether an account has its own settings");
                    None
                });
                if self.account_ui.table.menu.as_ref() == Some(&id) {
                    self.account_ui.table.own_settings = Some((id, settings));
                }
                Task::none()
            }
            Action::OwnSettings(id, own) => self.change_own_settings(id, own, false),
            Action::OwnSettingsDiscard(id) => self.change_own_settings(id, false, true),
            Action::OwnSettingsCancel => match self.account_ui.table.confirm_shared.take() {
                // Back in the menu, on the item that asked.
                Some(id) => iced::widget::operation::focus(table::own_settings_item_id(&id))
                    .map(cosmic::Action::App),
                None => Task::none(),
            },
            Action::OwnSettingsChanged { id, own, result } => {
                // Its own settings may have sent its work elsewhere, which the
                // row says until the account is checked again.
                let check = if matches!(&result, Ok(Some(settings)) if !own && !settings.own) {
                    self.check_changed_account(&id, now_ms())
                } else {
                    Task::none()
                };
                let table = &mut self.account_ui.table;
                match result {
                    // The menu was closed meanwhile.
                    Ok(Some(_)) if table.menu.as_ref() != Some(&id) => {}
                    Ok(Some(settings)) => {
                        table.own_settings = Some((id.clone(), Some(settings)));
                        // It kept its own where going back would lose changes.
                        if settings.own && !own {
                            let focus = dialog_ui::Question::DeleteOwnSettings.focus(
                                table::own_settings_cancel_id(&id),
                                table::own_settings_confirm_id(&id),
                            );
                            table.confirm_shared = Some(id);
                            return focus;
                        }
                        if table.confirm_shared.take().is_some() {
                            let focus =
                                iced::widget::operation::focus(table::own_settings_item_id(&id))
                                    .map(cosmic::Action::App);
                            return Task::batch([check, focus]);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.status = Some(TransientNotice::failure(
                            Raised::Asked,
                            "Couldn't change the account's settings.",
                            error,
                        ));
                    }
                }
                check
            }
            Action::AddMenu(open) => {
                self.account_ui.table.add_menu = open;
                if open {
                    self.account_ui.table.menu = None;
                    self.account_ui.table.provider_menu = None;
                    self.account_ui.table.neighbour = None;
                }
                self.account_menu_focus()
            }
            Action::Sort(sort) => {
                self.account_ui.table.sort = sort;
                Task::none()
            }
            Action::Collapse(provider) => {
                let collapsed = &mut self.account_ui.table.collapsed;
                if !collapsed.remove(&provider) {
                    collapsed.insert(provider);
                }
                Task::none()
            }
            Action::History(provider) => {
                let shown = !self.shows_usage_history(provider);
                // Shown is how it starts, so only hiding it is a choice to keep.
                let chosen = (!shown).then_some(false);
                self.settings.set_usage_history_shown(provider, chosen);
                self.save_settings_task(false)
            }
            Action::ProviderMenu(provider) => {
                self.account_ui.table.close_popups();
                self.account_ui.table.provider_menu = provider;
                self.account_menu_focus()
            }
            Action::ChartRange(range) => {
                if self.account_ui.table.range == range {
                    return Task::none();
                }
                self.account_ui.table.range = range;
                self.settings.usage_history_days = range.days();
                Task::batch([self.save_settings_task(false), self.refresh_forecasts()])
            }
        }
    }

    fn open_accounts_at_top(&mut self) -> Task<Message> {
        let open = self.update_account_ui(Action::OpenPane);
        Task::batch([
            open,
            iced::widget::operation::snap_to(
                table::scroll_id(),
                iced::widget::scrollable::RelativeOffset::START,
            )
            .map(cosmic::Action::App),
        ])
    }

    /// Asks the device whether the Codex account `id` has settings of its own,
    /// after making it so where `own` says. Only a home that cagents made can
    /// be changed.
    fn ask_own_settings(
        &self,
        id: AccountId,
        own: Option<bool>,
        discard: bool,
        reply: impl FnOnce(Result<Option<account::home::OwnSettings>, String>) -> Action
        + Send
        + 'static,
    ) -> Task<Message> {
        let Some(key) = self
            .account_ui
            .account(&id)
            .and_then(|state| table::own_settings_key(&state.account))
        else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                crate::device_service::account_own_settings(
                    crate::terminal_ipc::named::AccountOwnSettings { key, own, discard },
                )
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::AccountUi(reply(result))
        })
    }

    fn change_own_settings(&mut self, id: AccountId, own: bool, discard: bool) -> Task<Message> {
        self.ask_own_settings(id.clone(), Some(own), discard, move |result| {
            Action::OwnSettingsChanged { id, own, result }
        })
    }

    /// Puts the keyboard in the pane's open menu, when one was opened with it.
    fn account_menu_focus(&self) -> Task<Message> {
        let table = &self.account_ui.table;
        if table.menu.is_none() && table.provider_menu.is_none() && !table.add_menu {
            return Task::none();
        }
        crate::ui_controls::enter_popover(table::open_menu_id())
    }

    /// Whether the Accounts pane shows `provider`'s usage history above its
    /// accounts: once there is some, unless the person hid it.
    pub(super) fn shows_usage_history(&self, provider: Provider) -> bool {
        self.has_usage_history(provider)
            && self.settings.usage_history_shown(provider).unwrap_or(true)
    }

    pub(super) fn has_usage_history(&self, provider: Provider) -> bool {
        self.account_ui
            .forecasts
            .providers
            .get(&provider)
            .is_some_and(forecast::ProviderForecast::has_history)
    }

    pub(super) fn account_probed(&mut self, reply: Reply) -> Task<Message> {
        let id = reply.account_id().clone();
        let Some(state) = self.account_ui.account(&id) else {
            return Task::none();
        };
        let provider = state.account.provider;
        let installed = self.account_ui.cli_installed(provider);
        let watch = self.login_watch(&id);
        let now = now_ms();
        let state = self.account_ui.account_mut(&id).expect("account checked");
        let was_confirmed = state.login_confirmed();
        let Some(completion) = state.probe.complete(reply, installed, watch, now) else {
            return Task::none();
        };
        let Completion::Applied(effects) = completion else {
            state.queued = None;
            if let Some(reading) = &mut state.reading_sign_in {
                reading.unanswered = true;
            }
            return self.routing_probe_finished(&id);
        };
        if effects.clear_login_terminal {
            state.end_sign_in();
        }
        // A failed read leaves the last answer standing, which confirms
        // nothing about a sign-in since; nor does one begun before that
        // sign-in worked.
        let confirmed = state.login_confirmed() && state.usage().failure.is_none();
        // One begun before the sign-in worked has the next one behind it.
        let ask_again = if state.queued.is_some() {
            None
        } else if effects.answered || confirmed {
            state.reading_sign_in = None;
            None
        } else {
            state.sign_in_not_read()
        };
        if confirmed {
            let answers = state.queued.is_none() && std::mem::take(&mut state.sign_in_unread);
            let signed_in = answers || !was_confirmed;
            state.confirmed.readings += 1;
            state.confirmed.sign_ins += u64::from(signed_in);
        }
        let present = state.probe.present();
        let registry_key = state.account.registry_key();
        self.account_ui.now_ms = now;
        let routing = self.routing_probe_finished(&id);
        if let Some(catalog) = effects.catalog
            && self
                .account_ui
                .take_account_catalog(&id, provider, catalog, now)
        {
            self.refresh_chat_drafts();
        } else {
            // A sign-in found or lost changes which agent new chats start on.
            self.note_draft_stand_ins(None);
        }
        if !present && self.account_ui.popover.as_ref() == Some(&id) {
            // Back to the list, which closes once it has nothing left.
            self.account_ui.popover = None;
            self.account_ui.popover_bar_choices = false;
        }
        let remember = registry_key
            .zip(effects.learned_identity)
            .map(|(key, identity)| self.remember_identity(&id, key, identity))
            .unwrap_or_else(Task::none);
        let publish = if effects.save_usage {
            self.save_live(id.clone())
        } else {
            Task::none()
        };
        let ask_again = ask_again.unwrap_or_else(Task::none);
        Task::batch([
            remember,
            publish,
            self.probe_queued(provider),
            routing,
            ask_again,
        ])
    }

    /// Records who a registered account's home reported it is.
    ///
    /// A managed account's address is remembered, so the next sign-in can be
    /// told apart from it before this window has probed it. A home that
    /// reports another login than the one it was added with had its
    /// credentials replaced: that is reported and requires an explicit
    /// acceptance, even when the reader started the sign-in themselves.
    pub(super) fn remember_identity(
        &mut self,
        id: &AccountId,
        key: uuid::Uuid,
        identity: Identity,
    ) -> Task<Message> {
        let Some(registered) = self.account_ui.registry.find(key) else {
            return Task::none();
        };
        if registered.conflicts_with(&identity) {
            if self
                .account_ui
                .login_changes_reported
                .get(id)
                .is_some_and(|reported| reported.same_login(&identity))
            {
                return Task::none();
            }
            // Another window may have just signed this account in to the
            // login it reports; only the registry as it stands can say.
            if self.account_ui.store.is_some() {
                if !self.account_ui.login_changes_unconfirmed.insert(id.clone()) {
                    // A reload to confirm it is already under way.
                    return Task::none();
                }
                return self.reload_registry();
            }
            self.report_login_change(id);
            return Task::none();
        }
        let learns = identity.email.is_some() && registered.email.is_none()
            || identity.organization.is_some() && registered.organization.is_none();
        self.account_ui.login_changes_reported.remove(id);
        if !learns {
            return Task::none();
        }
        self.save_registry(RegistrySaveOrigin::Background, move |registry| {
            registry.observe_identity(key, &identity);
        })
    }

    /// Reports, once per login, that `id`'s home is signed in to another
    /// login than the one it was added with - if it still is.
    pub(super) fn report_login_change(&mut self, id: &AccountId) {
        let Some(account) = self.account_ui.account(id) else {
            return;
        };
        let Some(LoginConflict::Changed { now, .. }) = self.account_ui.login_conflict(account)
        else {
            return;
        };
        let Some(identity) = account.usage().identity.clone() else {
            return;
        };
        let name = self.account_ui.display_name(account);
        if self
            .account_ui
            .login_changes_reported
            .insert(id.clone(), identity.clone())
            .is_some_and(|reported| reported.same_login(&identity))
        {
            return;
        }
        tracing::warn!(
            account = %id,
            "account home reports a different login than it was added with"
        );
        self.status = Some(TransientNotice::error(
            Raised::Background,
            format!(
                "{name} is now signed in to a different login ({now}) than it was added with. Sign it in again, or remove it."
            ),
        ));
    }

    /// A synchronous fence covering discovery and terminals awaiting spawn.
    pub(super) fn codex_browser_busy(&self) -> bool {
        self.account_ui.browser_preparing || self.account_ui.preparing_browser_login.is_some() || self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && !matches!(self.cards.get(&card.id), Some(CardRuntime::Failed(_)))
                && matches!(&card.kind, CardKind::Terminal(session)
                    if account::login::is_codex_browser(&session.launch) && !terminal_ended(session))
        })
    }

    /// What `card`'s browser sign-in says while another one keeps it from
    /// starting, naming the control that signs in to the same account.
    pub(in crate::app) fn browser_sign_in_busy(&self, card: CardId) -> &'static str {
        let listed = matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(session))
                if self
                    .account_ui
                    .accounts
                    .iter()
                    .any(|state| signs_in(&state.account, &session.launch))
        );
        if listed {
            account::login::PORT_BUSY_AGAIN
        } else {
            account::login::PORT_BUSY
        }
    }

    /// Leads to the terminal `id` is signing in from, which may be in another
    /// project than the one on screen, or in none.
    fn show_running_sign_in(&mut self, id: &AccountId) -> Task<Message> {
        self.close_account_popover();
        self.account_ui.table.close_popups();
        if let Some(card) = self.running_sign_in_card(id) {
            return cosmic::task::message(Message::Sidebar(SidebarAction::OpenCard { card }));
        }
        self.status = Some(TransientNotice::warning(
            Raised::Asked,
            if self.sign_in_closing(id) {
                "This account's last sign-in is still closing. Try again in a moment."
            } else {
                "This account's sign-in is already starting."
            },
        ));
        Task::none()
    }

    /// Finds the CLI to sign in with off the interface thread, as probes do.
    pub(super) fn sign_in(&mut self, id: AccountId, device: bool) -> Task<Message> {
        // The computer this window shows signs Codex in with a code, so this
        // computer's browser and its callback port have no part in it.
        let device = device || crate::device::is_remote();
        self.sign_ins.asked_in = None;
        let Some(account) = self
            .account_ui
            .account(&id)
            .map(|state| state.account.clone())
        else {
            return Task::none();
        };
        if self.account_sign_in_running(&account) {
            return self.show_running_sign_in(&id);
        }
        let owner = self
            .account_ui
            .account(&id)
            .expect("account checked above")
            .owner;
        // The code signs in to the same home, so a taken browser sign-in is
        // no reason to send the person looking for another control.
        let device = if account.provider == Provider::Codex && !device && self.codex_browser_busy()
        {
            self.status = Some(code_instead_notice());
            true
        } else {
            device
        };
        self.account_ui.preparing_logins.insert(owner);
        if account.provider == Provider::Codex && !device {
            self.account_ui.preparing_browser_login = Some(owner);
        }
        if crate::device::is_remote() {
            self.close_account_popover();
            self.account_ui.table.close_popups();
            return cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    match crate::device_service::request(
                        crate::device_service::Operation::AccountLogin { account },
                    )? {
                        crate::device_service::Reply::Login(recipe) => Ok(recipe),
                        _ => Err("The device didn't start the sign-in.".into()),
                    }
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                Message::AccountUi(Action::RemoteLogin(id, owner, result))
            });
        }
        self.close_account_popover();
        self.account_ui.table.close_popups();
        let provider = account.provider;
        cosmic::task::future(async move {
            let search_path = probe::search_path().await;
            let prepared = tokio::task::spawn_blocking(move || {
                let device =
                    device || (account.provider == Provider::Codex && browser_login_blocked()?);
                probe::find_executable(account.provider.executable(), search_path.as_deref())
                    .map(|program| (device, (program, search_path)))
                    .ok_or_else(|| {
                        format!("{} is not installed", probe::cli_name(account.provider))
                    })
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            let (device, program) = match prepared {
                Ok((device, program)) => (device, Ok(program)),
                Err(error) => (device, Err(error)),
            };
            Message::AccountUi(Action::LoginReady {
                owner,
                id,
                provider,
                device,
                program,
            })
        })
    }

    #[cfg(test)]
    pub(super) fn open_login(
        &mut self,
        id: &AccountId,
        _provider: Provider,
        device: bool,
        program: Result<PathBuf, String>,
    ) -> Task<Message> {
        self.open_login_prepared(
            id,
            _provider,
            device,
            program.map(|program| (program, probe::current_search_path())),
        )
    }

    pub(super) fn open_login_prepared(
        &mut self,
        id: &AccountId,
        _provider: Provider,
        device: bool,
        program: Result<(PathBuf, Option<std::ffi::OsString>), String>,
    ) -> Task<Message> {
        let program = match program {
            Ok(program) => Some(program),
            Err(error) => {
                self.status = Some(TransientNotice::failure(
                    Raised::Asked,
                    "Couldn't start the sign-in.",
                    error,
                ));
                return Task::none();
            }
        };
        let Some(state) = self.account_ui.account(id) else {
            return Task::none();
        };
        // Discovery is asynchronous: another request may have opened this
        // home's login before this one found the CLI.
        if self.account_sign_in_running(&state.account) {
            return self.show_running_sign_in(id);
        }
        let launch =
            program
                .zip(std::env::var_os("HOME"))
                .and_then(|((program, search_path), home)| {
                    login_launch_with_path(
                        &state.account,
                        &program,
                        PathBuf::from(home),
                        device,
                        search_path.as_deref(),
                    )
                });
        let Some(launch) = launch else {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                format!("{} could not be started to sign in.", state.name()),
            ));
            return Task::none();
        };
        self.open_account_sign_in(id, launch)
    }

    pub(super) fn login_watch(&self, id: &AccountId) -> LoginWatch {
        let Some(terminal) = self
            .account_ui
            .account(id)
            .and_then(|state| state.sign_in_terminal)
        else {
            return LoginWatch::NoTerminal;
        };
        let running = self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal && !terminal_ended(session))
                && !matches!(self.cards.get(&card.id), Some(CardRuntime::Failed(_)))
        });
        let succeeded = !running
            && self.durable.cards.iter().any(|card| {
                matches!(&card.kind, CardKind::Terminal(session)
                    if session.id == terminal && signed_in(session))
            });
        if running {
            LoginWatch::Running
        } else {
            LoginWatch::Ended { succeeded }
        }
    }

    pub(super) fn refresh_login_watch(&mut self, id: &AccountId, now: Millis) {
        let watch = self.login_watch(id);
        if let Some(state) = self.account_ui.account_mut(id)
            && state.probe.watch_login(watch, now)
        {
            state.end_sign_in();
        }
    }

    pub(super) fn finish_login_preparation(&mut self, id: &AccountId, owner: u64) -> bool {
        // Release only this request's reservation, never a replacement home's.
        self.account_ui.preparing_logins.remove(&owner);
        if self.account_ui.preparing_browser_login == Some(owner) {
            self.account_ui.preparing_browser_login = None;
        }
        self.account_ui
            .account(id)
            .is_some_and(|state| state.owner == owner)
    }

    pub(in crate::app) fn expected_account_login(&self, account: &Account) -> Option<Identity> {
        account
            .registry_key()
            .and_then(|key| self.account_ui.registry.find(key))
            .map(|registered| registered.identity())
    }
    pub(in crate::app) fn account_login_change(&self, account: &Account) -> Option<String> {
        let state = self.account_ui.account(&account.id())?;
        if &state.account != account {
            return None;
        }
        match self.account_ui.login_conflict(state)? {
            conflict @ LoginConflict::Changed { .. } => Some(conflict.detail()),
            _ => None,
        }
    }

    pub(in crate::app) fn account_login_confirmed(&self, id: &AccountId) -> LoginConfirmed {
        self.account_ui
            .account(id)
            .map(|state| state.confirmed)
            .unwrap_or_default()
    }

    /// Whether a sign-in to `account` has just worked in this window, which
    /// is still reading what it signed in as.
    pub(in crate::app) fn account_reading_sign_in(&self, account: &Account) -> bool {
        self.account_ui
            .account(&account.id())
            .and_then(|state| state.reading_sign_in)
            .is_some_and(|reading| reading.awaited(now_ms()))
    }

    /// Whether a sign-in to `account` worked in this window since a
    /// conversation failed at `failed_at`, and the account hasn't said what
    /// it signed in as. A later failure is about that sign-in itself.
    pub(in crate::app) fn account_sign_in_unread(
        &self,
        account: &Account,
        failed_at: Option<Millis>,
    ) -> bool {
        self.account_ui
            .account(&account.id())
            .and_then(|state| state.reading_sign_in)
            .is_some_and(|reading| {
                !reading.awaited(now_ms()) && failed_at.is_none_or(|at| at <= reading.since)
            })
    }

    /// Whether a sign-in to the account `id` is open.
    pub(in crate::app) fn signing_in(&self, id: &AccountId) -> bool {
        self.account_ui
            .account(id)
            .is_some_and(|state| self.account_sign_in_running(&state.account))
    }

    /// The terminal `id` is signing in from, while it can be shown. A sign-in
    /// still being prepared has none yet, and one being closed is hidden.
    pub(in crate::app) fn running_sign_in_card(&self, id: &AccountId) -> Option<CardId> {
        self.account_sign_in_card(&self.account_ui.account(id)?.account, |card| {
            !self.closes_out_of_sight(card)
        })
    }

    /// Whether the only terminal `id` is signing in from is hidden until the
    /// daemon has closed it.
    pub(in crate::app) fn sign_in_closing(&self, id: &AccountId) -> bool {
        self.running_sign_in_card(id).is_none()
            && self.account_ui.account(id).is_some_and(|state| {
                self.account_sign_in_card(&state.account, |_| true)
                    .is_some()
            })
    }

    pub(in crate::app) fn account_sign_in_running(&self, account: &Account) -> bool {
        self.account_ui.account(&account.id()).is_some_and(|state| {
            state.account == *account && self.account_ui.preparing_logins.contains(&state.owner)
        }) || self.account_sign_in_card(account, |_| true).is_some()
    }

    /// The first terminal signing in to `account` that `wanted` takes.
    fn account_sign_in_card(
        &self,
        account: &Account,
        wanted: impl Fn(CardId) -> bool,
    ) -> Option<CardId> {
        let wanted = |card: CardId| {
            !matches!(self.cards.get(&card), Some(CardRuntime::Failed(_))) && wanted(card)
        };
        // Within an update the workspace or the accounts may have moved on
        // from the index, which the update's end brings up to date.
        if !self.sign_ins_current() {
            return self
                .running_sign_ins()
                .find(|(card, launch)| wanted(*card) && signs_in(account, launch))
                .map(|(card, _)| card);
        }
        let listed = self
            .account_ui
            .account(&account.id())
            .is_some_and(|state| state.account == *account);
        self.sign_ins
            .running
            .iter()
            .find(|sign_in| {
                wanted(sign_in.card)
                    && if listed {
                        sign_in.accounts.contains(account)
                    } else {
                        signs_in(account, &sign_in.launch)
                    }
            })
            .map(|sign_in| sign_in.card)
    }

    /// The open terminals running a provider's sign-in whose process has not
    /// ended, whether or not their runtime failed. A pass over every card.
    pub(super) fn running_sign_ins(&self) -> impl Iterator<Item = (CardId, &LaunchRecipe)> {
        #[cfg(test)]
        SIGN_IN_SCANS.with(|count| count.set(count.get() + 1));
        self.durable
            .cards
            .iter()
            .filter_map(|card| match &card.kind {
                CardKind::Terminal(session)
                    if card.existence.is_open()
                        && is_sign_in(&session.launch)
                        && !terminal_ended(session) =>
                {
                    Some((card.id, &session.launch))
                }
                _ => None,
            })
    }

    /// Whether [`Self::sign_ins`] was read from the current workspace and
    /// matched against the current accounts.
    pub(super) fn sign_ins_current(&self) -> bool {
        self.sign_ins.source.as_ptr() == Arc::as_ptr(&self.durable)
            && self.sign_ins.accounts == self.account_ui.revision
    }

    /// Brings [`Self::sign_ins`] up to the workspace and the accounts, at the
    /// end of an update, so the frame it ends in looks the sign-ins up.
    ///
    /// The cards are read again only when the workspace changed, which is
    /// how a sign-in terminal opens, ends or closes. The accounts each signs
    /// in to are matched again when the accounts may have changed, which
    /// costs nothing while no sign-in runs.
    ///
    /// Answers the sign-ins that have worked since it last ran, each to be
    /// taken up by an update of its own (see [`Self::sign_in_worked`]).
    pub(in crate::app) fn sync_sign_ins(&mut self) -> Task<Message> {
        if self.sign_ins_current() {
            return Task::none();
        }
        let mut worked = Vec::new();
        let mut moved_on = false;
        if self.sign_ins.source.as_ptr() != Arc::as_ptr(&self.durable) {
            let running = self
                .running_sign_ins()
                .map(|(card, launch)| RunningSignIn {
                    card,
                    launch: launch.clone(),
                    accounts: Vec::new(),
                })
                .collect();
            worked = std::mem::replace(&mut self.sign_ins.running, running)
                .into_iter()
                .map(|ended| ended.card)
                .filter(|card| self.sign_in_finished(*card))
                .collect();
            let mut returns = std::mem::take(&mut self.sign_ins.returns);
            returns.retain(|card, _| {
                self.card_state(*card)
                    .is_some_and(|state| state.existence.is_open())
            });
            self.sign_ins.returns = returns;
            self.sign_ins.source = Arc::downgrade(&self.durable);
            // Nothing else looks at a sign-in that has stopped until its tab
            // starts it over or closes, which is a change to the workspace.
            moved_on =
                self.account_ui.logins.iter().any(|login| {
                    login.phase != LoginPhase::Waiting && self.sign_in_moved_on(login)
                });
        }
        for sign_in in &mut self.sign_ins.running {
            sign_in.accounts = self
                .account_ui
                .accounts
                .iter()
                .filter(|state| signs_in(&state.account, &sign_in.launch))
                .map(|state| state.account.clone())
                .collect();
        }
        self.sign_ins.accounts = self.account_ui.revision;
        Task::batch(
            worked
                .into_iter()
                .map(|card| cosmic::task::message(Message::AccountUi(Action::SignInWorked(card))))
                .chain(
                    moved_on.then(|| cosmic::task::message(Message::AccountUi(Action::LoginTick))),
                ),
        )
    }

    /// Opens a terminal running a provider's login, which keeps no
    /// transcript (see [`is_sign_in`]), and names it for what it is doing.
    pub(super) fn open_login_terminal(
        &mut self,
        launch: LaunchRecipe,
        title: String,
    ) -> (Task<Message>, TerminalId) {
        // The login runs from the home directory, which no worktree owns.
        // Opening files the card with the view the reader is looking at, as
        // every pane opened elsewhere is (see `file_in_view`), so the next
        // scope rebuild keeps it in the strip it was opened in.
        let session = fresh_terminal_session(launch);
        let terminal = session.id;
        let task = self.insert_filed_terminal_card(session, None, None, Some(title));
        (task, terminal)
    }

    /// The open card running a sign-in to `home`, if any.
    pub(super) fn sign_in_card(&self, provider: Provider, home: &Path) -> Option<CardId> {
        let variable = account::home_variable(provider);
        self.durable
            .cards
            .iter()
            .find(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Terminal(session)
                    if is_sign_in(&session.launch)
                        && match variable {
                            Some(variable) => session
                                .launch
                                .environment
                                .get(variable)
                                .is_some_and(|value| Path::new(value) == home),
                            None => {
                                antigravity::selected_home(&session.launch.arguments)
                                    == Ok(Some(home))
                            }
                        })
            })
            .map(|card| card.id)
    }

    /// Whether `login`'s tab runs another terminal than the one its home was
    /// last asked about: someone chose to try signing in again.
    pub(super) fn sign_in_started_over(&self, login: &Login) -> bool {
        let Some(card) = self.sign_in_card(login.provider, &login.home) else {
            return false;
        };
        match login.asked_of {
            Some(asked) => sign_in_terminal(self.card_state(card)) != Some(asked),
            // That one never ran, and may start under the same id.
            None => matches!(
                self.cards.get(&card),
                Some(CardRuntime::Loading | CardRuntime::Terminal(_))
            ),
        }
    }

    /// Whether what was last found out about `login` no longer holds: its tab
    /// started it over, or it failed and its tab no longer offers another try.
    pub(super) fn sign_in_moved_on(&self, login: &Login) -> bool {
        match login.phase {
            LoginPhase::Unfinished => {
                // A tab off the strip says how its program ended only once it
                // is shown. One that ended well offers no other try.
                self.sign_in_card(login.provider, &login.home)
                    .is_none_or(|card| self.sign_in_finished(card))
                    || self.sign_in_started_over(login)
            }
            LoginPhase::Waiting => login.attempts > 0 && self.sign_in_started_over(login),
            LoginPhase::Unconfirmed
            | LoginPhase::SaveFailed
            | LoginPhase::CallbackBlocked
            | LoginPhase::CodeStarted => self.sign_in_started_over(login),
            LoginPhase::Verifying
            | LoginPhase::Settling
            | LoginPhase::Discarding
            | LoginPhase::SaveWaiting
            | LoginPhase::DiscardWaiting
            | LoginPhase::PreparingCode(_)
            | LoginPhase::DiscardFailed => false,
        }
    }

    /// Takes up the sign-ins an earlier run left pending: one whose terminal
    /// this window restored carries on as if nothing happened, and one old
    /// enough that no window can still be running it is asked who it signed
    /// in as, which registers or deletes it. One that carries on says again
    /// what its account was made without, which the reader may have missed.
    pub(super) fn recover_logins(&mut self) -> Task<Message> {
        let Some(homes) = self.account_ui.homes.clone() else {
            return Task::none();
        };
        let mut restored_homes = Vec::new();
        let now = now_ms();
        let pending: Vec<registry::Pending> = self.account_ui.registry.pending().to_vec();
        for pending in pending {
            if self
                .account_ui
                .logins
                .iter()
                .any(|login| login.key == pending.key)
            {
                continue;
            }
            let home = homes.path(pending.provider, pending.key);
            let restored = self.sign_in_card(pending.provider, &home).is_some();
            if !restored && now.saturating_sub(pending.started_at) < RECOVER_AFTER {
                continue;
            }
            if restored {
                restored_homes.push((pending.provider, pending.key, home.clone()));
            }
            self.account_ui.logins.push(Login {
                provider: pending.provider,
                key: pending.key,
                home,
                phase: LoginPhase::Waiting,
                attempts: 0,
                asked_of: None,
                next_check: 0,
                started_at: pending.started_at,
                recovered: !restored,
                after_busy: false,
                duplicate_of: None,
                refusal_noticed: false,
                discard_failures: 0,
                discard_cancelled_code: false,
            });
        }
        // A device keeps its accounts' files to itself.
        if crate::device::is_remote() {
            return Task::none();
        }
        Task::batch(
            restored_homes
                .into_iter()
                .map(|(provider, key, home)| read_left_out(provider, key, home)),
        )
    }

    /// Finds the folders an agent has run in that no account uses. Another computer's
    /// aren't looked for.
    fn look_for_unused_folders(&self) -> Task<Message> {
        if crate::device::is_remote() {
            return Task::none();
        }
        let Some(user_home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return Task::none();
        };
        let registry = self.account_ui.registry.clone();
        let homes = self.account_ui.homes.clone();
        cosmic::task::future(async move {
            let found = tokio::task::spawn_blocking(move || {
                account::folder::unused_folders(&user_home, &registry, homes.as_ref())
            })
            .await
            .unwrap_or_default();
            Message::AccountUi(Action::LinkFolders(found))
        })
    }

    /// Works out from the folder at `raw_path` whose it is, or asks where its
    /// files can't tell, as they can't from here on another computer.
    fn tell_whose_folder(&mut self, raw_path: String) -> Task<Message> {
        if crate::device::is_remote() {
            return self.link_told(&raw_path, Ok(None));
        }
        self.account_ui.table.linking = true;
        cosmic::task::future(async move {
            let path = raw_path.clone();
            let result = tokio::task::spawn_blocking(move || {
                let folder =
                    account::expand_linked_home(path.trim(), std::env::var_os("HOME").as_deref())?;
                match folder.metadata() {
                    Ok(found) if found.is_dir() => Ok(account::folder::provider_of(&folder)),
                    Ok(_) => Err(format!("{} is not a folder", folder.display())),
                    Err(error) => Err(format!("{}: {error}", folder.display())),
                }
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::AccountUi(Action::LinkTold {
                path: raw_path,
                result,
            })
        })
    }

    fn link_told(&mut self, path: &str, result: Result<Option<Provider>, String>) -> Task<Message> {
        self.account_ui.table.linking = false;
        let used: Vec<Provider> = Account::PROVIDERS
            .into_iter()
            .filter(|provider| self.account_ui.uses(*provider))
            .collect();
        let Some(link) = self
            .account_ui
            .table
            .link
            .as_mut()
            .filter(|link| link.path == path)
        else {
            return Task::none();
        };
        match result {
            Ok(Some(provider)) if used.contains(&provider) => {
                link.provider = Some(provider);
                self.link_account_home()
            }
            Ok(Some(provider)) => {
                self.status = Some(
                    TransientNotice::warning(
                        Raised::Asked,
                        format!(
                            "That folder is for {}, which is turned off. Turn it on to add the folder.",
                            provider.label()
                        ),
                    )
                    .with_key(NoticeKey::AccountLink),
                );
                Task::none()
            }
            Ok(None) => {
                link.ask = true;
                // Add is what was pressed, and it waits for the answer.
                used.first().map_or_else(Task::none, |first| {
                    crate::ui_controls::return_focus(table::link_agent_id(*first))
                        .map(cosmic::Action::App)
                })
            }
            Err(error) => self.update_account_ui(Action::LinkReady {
                key: uuid::Uuid::new_v4(),
                result: Err(RequestError::Failed(error)),
            }),
        }
    }

    /// Links an existing provider home without copying, signing out, or
    /// taking ownership of any files in it. Validation and the registry write
    /// run off the interface thread.
    pub(super) fn link_account_home(&mut self) -> Task<Message> {
        let Some(link) = &self.account_ui.table.link else {
            return Task::none();
        };
        if self.account_ui.table.linking || link.path.trim().is_empty() {
            return Task::none();
        }
        let raw_path = link.path.clone();
        let Some(provider) = link.provider else {
            return self.tell_whose_folder(raw_path);
        };
        self.account_ui.table.linking = true;
        let key = uuid::Uuid::new_v4();
        if crate::device::is_remote() {
            return cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    remote_lifecycle::<(Registry, uuid::Uuid)>(account::remote::Operation::Link {
                        provider,
                        key,
                        path: raw_path,
                    })
                })
                .await
                .map_err(|error| RequestError::Failed(error.to_string()))
                .and_then(|result| result);
                let (key, result) = match result {
                    Ok((registry, linked)) => (linked, Ok(registry)),
                    Err(error) => (key, Err(error)),
                };
                Message::AccountUi(Action::LinkReady {
                    key,
                    result: result.map(Box::new),
                })
            });
        }
        let store = self.account_ui.store.clone();
        let homes = self.account_ui.homes.clone();
        let fallback = self.account_ui.registry.clone();
        let system_home = Account::system(provider).resolved_home();
        cosmic::task::future(async move {
            let supported = if provider == Provider::Antigravity {
                probe::require_installed_antigravity_account_home().await
            } else {
                Ok(())
            };
            let result = tokio::task::spawn_blocking(move || {
                supported?;
                let raw_path = raw_path.trim();
                let _lifecycle = homes
                    .as_ref()
                    .map(Homes::lifecycle_lock)
                    .transpose()
                    .map_err(|error| error.to_string())?;
                let chosen =
                    account::expand_linked_home(raw_path, std::env::var_os("HOME").as_deref())?;
                let path = std::fs::canonicalize(&chosen)
                    .map_err(|error| format!("{}: {error}", chosen.display()))?;
                crate::secure_file::validate_owned_directory(&path)
                    .map_err(|error| error.to_string())?;
                let change = |registry: &mut Registry| {
                    registry.link(
                        provider,
                        key,
                        path,
                        system_home.as_deref(),
                        homes.as_ref(),
                        now_ms(),
                    )
                };
                match store {
                    Some(store) => store
                        .update(change)
                        .map_err(|error| error.to_string())
                        .and_then(|(registry, result)| result.map(|key| (registry, key))),
                    None => {
                        let mut registry = fallback;
                        let key = change(&mut registry)?;
                        Ok((registry, key))
                    }
                }
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            let (key, result) = match result {
                Ok((registry, linked)) => (linked, Ok(registry)),
                Err(error) => (key, Err(RequestError::Failed(error))),
            };
            Message::AccountUi(Action::LinkReady {
                key,
                result: result.map(Box::new),
            })
        })
    }

    /// Creates the new account's home off the interface thread, with the
    /// reader's shared entries linked in, and finds its CLI.
    ///
    /// Codex signs in with a code by itself where its browser sign-in is
    /// taken: both end in the same account.
    pub(super) fn add_account(&mut self, provider: Provider, device: bool) -> Task<Message> {
        if crate::device::is_remote() {
            self.account_ui.table.close_popups();
            self.close_account_popover();
            return cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    remote_lifecycle(account::remote::Operation::Create {
                        provider,
                        copy_codex_config: false,
                    })
                })
                .await
                .map_err(|error| RequestError::Failed(error.to_string()))
                .and_then(|result| result);
                Message::AccountUi(Action::RemoteHomeReady(provider, result))
            });
        }
        self.account_ui.table.close_popups();
        self.close_account_popover();
        if login_arguments(provider, device).is_none() {
            return Task::none();
        }
        let Some(homes) = self.account_ui.homes.clone() else {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "Can't add accounts: Cagents found no folder on this computer to keep them in.",
            ));
            return Task::none();
        };
        let busy = provider == Provider::Codex && !device && self.codex_browser_busy();
        if busy {
            self.status = Some(code_instead_notice());
        } else if provider == Provider::Codex && !device {
            self.account_ui.browser_preparing = true;
        }
        self.prepare_account_home(homes, provider, device || busy, None)
    }

    /// Whether `login` waits on a page in this computer's browser.
    pub(super) fn signs_in_by_browser(&self, login: &Login) -> bool {
        self.sign_in_card(login.provider, &login.home)
            .and_then(|card| self.card_state(card))
            .is_some_and(|card| {
                matches!(&card.kind, CardKind::Terminal(session)
                    if account::login::is_codex_browser(&session.launch))
            })
    }

    /// Gives up a new account's browser sign-in for one with a code. The code
    /// gets a home of its own, as the browser's answer may still reach the
    /// one it was asked for.
    fn use_code_instead(&mut self, key: uuid::Uuid) -> Task<Message> {
        if !self
            .account_ui
            .logins
            .iter()
            .any(|login| login.key == key && login.can_use_code())
        {
            return Task::none();
        }
        let cancelled = self.update_account_ui(Action::CancelLogin(key));
        Task::batch([cancelled, self.add_account(Provider::Codex, true)])
    }

    pub(super) fn use_code_for_blocked_login(&mut self, key: uuid::Uuid) -> Task<Message> {
        if crate::device::is_remote() {
            return Task::none();
        }
        let Some(index) = self.account_ui.logins.iter().position(|login| {
            login.key == key
                && login.provider == Provider::Codex
                && login.phase == LoginPhase::CallbackBlocked
        }) else {
            return Task::none();
        };
        let Some(homes) = self.account_ui.homes.clone() else {
            self.status = Some(
                TransientNotice::error(
                    Raised::Asked,
                    "Can't add accounts: Cagents found no folder on this computer to keep them in.",
                )
                .with_key(NoticeKey::SignIn(key)),
            );
            return Task::none();
        };
        let request = uuid::Uuid::new_v4();
        self.account_ui.logins[index].phase = LoginPhase::PreparingCode(request);
        self.prepare_account_home(
            homes,
            Provider::Codex,
            true,
            Some(BlockedCodeRecovery {
                login: key,
                request,
            }),
        )
    }

    pub(super) fn prepare_account_home(
        &self,
        homes: Homes,
        provider: Provider,
        device: bool,
        recovery: Option<BlockedCodeRecovery>,
    ) -> Task<Message> {
        let store = self.account_ui.store.clone();
        cosmic::task::future(async move {
            let search_path = probe::search_path().await;
            // An Antigravity too old to name its home would sign in to the
            // system account, so it is asked before a home is made for it.
            let supported = match provider {
                Provider::Antigravity => {
                    match probe::find_executable(provider.executable(), search_path.as_deref()) {
                        Some(program) => {
                            probe::require_antigravity_account_home(
                                &program,
                                search_path.as_deref(),
                            )
                            .await
                        }
                        None => Ok(()),
                    }
                }
                _ => Ok(()),
            };
            let result = tokio::task::spawn_blocking(move || {
                supported?;
                let code_instead =
                    provider == Provider::Codex && !device && browser_login_blocked()?;
                let program = probe::find_executable(provider.executable(), search_path.as_deref())
                    .ok_or_else(|| format!("{} is not installed", probe::cli_name(provider)))?;
                let system = Account::system(provider).resolved_home();
                let create = || homes.create(provider, system.as_deref());
                let (key, home) = match &store {
                    Some(store) => store.create_pending(&homes, provider, now_ms(), create),
                    None => create(),
                }
                .map_err(|error| format!("Its home could not be created and recorded: {error}"))?;
                let left_out = left_out_names(provider, system.as_deref(), &home);
                Ok((left_out, code_instead, (key, home, program, search_path)))
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            let (left_out, code_instead, result) = match result {
                Ok((left_out, code_instead, ready)) => (left_out, code_instead, Ok(ready)),
                Err(error) => (Vec::new(), false, Err(error)),
            };
            Message::AccountUi(Action::HomeReady {
                provider,
                device,
                recovery,
                left_out,
                code_instead,
                result,
            })
        })
    }

    /// Says which settings the account being added got its copy
    /// without, once its sign-in is open. The reader would otherwise
    /// expect them to go on working there. It stays until dismissed, since
    /// they are looking at the sign-in when it appears.
    pub(super) fn tell_left_out(&mut self, key: uuid::Uuid, left_out: &[String]) {
        let Some(login) = self
            .account_ui
            .logins
            .iter()
            .find(|login| login.key == key)
            // One cancelled while its home was made opens no sign-in.
            .filter(|login| login.phase != LoginPhase::Discarding && !login.discard_cancelled_code)
            .filter(|_| !left_out.is_empty())
        else {
            return;
        };
        let kinds = account::home::kinds_left_out(left_out);
        let names = left_out.join(", ");
        let message = match login.provider {
            // Their other accounts go on reading the one file.
            Provider::Codex => format!(
                "This account has its own copy of your Codex configuration without {kinds} ({names}), so it uses the sign-in you choose. Later changes to your config.toml don't reach the copy."
            ),
            _ => format!(
                "Your Claude settings were copied without {kinds} ({names}), so the account uses the sign-in you choose."
            ),
        };
        self.status = Some(TransientNotice::success(Raised::Asked, message).until_dismissed());
    }

    pub(super) fn open_account_login(
        &mut self,
        provider: Provider,
        device: bool,
        recovery: Option<BlockedCodeRecovery>,
        result: Result<(uuid::Uuid, PathBuf, PathBuf, Option<std::ffi::OsString>), String>,
    ) -> Task<Message> {
        let mut source = None;
        if let Some(recovery) = recovery {
            source = self.account_ui.logins.iter().position(|login| {
                login.key == recovery.login
                    && login.provider == provider
                    && login.phase == LoginPhase::PreparingCode(recovery.request)
            });
            if source.is_none() {
                if self
                    .account_ui
                    .cancelled_code_preparations
                    .remove(&recovery)
                    && let Ok((key, home, ..)) = result
                {
                    return self.discard_cancelled_code_home(key, home);
                }
                return Task::none();
            }
        }
        if provider == Provider::Codex && !device {
            self.account_ui.browser_preparing = false;
        }
        let (key, home, program, search_path) = match result {
            Ok(ready) => ready,
            Err(error) => {
                let notice = TransientNotice::failure(
                    Raised::Asked,
                    settings_to_correct_first(&error).unwrap_or_else(|| {
                        format!(
                            "Couldn't add {} {} account. Try again.",
                            article(provider, false),
                            provider.label()
                        )
                    }),
                    error,
                );
                self.account_home_failed(source, notice);
                return Task::none();
            }
        };
        let account = Account::managed(provider, key, home.clone());
        let launch = std::env::var_os("HOME").and_then(|reader_home| {
            login_launch_with_path(
                &account,
                &program,
                PathBuf::from(reader_home),
                device,
                search_path.as_deref(),
            )
        });
        let Some(launch) = launch else {
            self.account_home_failed(
                source,
                TransientNotice::error(
                    Raised::Asked,
                    format!(
                        "{} could not be started to sign in.",
                        probe::cli_name(provider)
                    ),
                ),
            );
            if source.is_some() {
                return self.discard_cancelled_code_home(key, home);
            }
            return self.discard_home(key, provider);
        };
        self.begin_account_login(provider, key, home, launch, source)
    }

    pub(super) fn account_home_failed(
        &mut self,
        source: Option<usize>,
        mut notice: TransientNotice,
    ) {
        if let Some(index) = source {
            let login = &mut self.account_ui.logins[index];
            login.phase = LoginPhase::CallbackBlocked;
            notice = notice.with_key(NoticeKey::SignIn(login.key));
        }
        self.status = Some(notice);
    }

    pub(super) fn discard_cancelled_code_home(
        &mut self,
        key: uuid::Uuid,
        home: PathBuf,
    ) -> Task<Message> {
        // A replay cannot abandon a code sign-in its first reply already opened.
        if self.account_ui.logins.iter().any(|login| login.key == key)
            || self.account_ui.registry.find(key).is_some()
        {
            return Task::none();
        }
        self.account_ui.logins.push(Login {
            phase: LoginPhase::Discarding,
            discard_cancelled_code: true,
            ..Login::new(Provider::Codex, key, home)
        });
        self.discard_home(key, Provider::Codex)
    }

    pub(super) fn begin_account_login(
        &mut self,
        provider: Provider,
        key: uuid::Uuid,
        home: PathBuf,
        launch: LaunchRecipe,
        source: Option<usize>,
    ) -> Task<Message> {
        let (task, terminal) = self.open_login_terminal(
            launch,
            format!(
                "Add {} {} account",
                article(provider, false),
                provider.label()
            ),
        );
        if let Some(index) = source {
            let installed = self.durable.cards.iter().any(|card| {
                card.existence.is_open()
                    && matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal)
            });
            let login = &mut self.account_ui.logins[index];
            if !installed {
                login.phase = LoginPhase::CallbackBlocked;
                return Task::batch([task, self.discard_cancelled_code_home(key, home)]);
            }
            login.phase = LoginPhase::CodeStarted;
            let original = login.key;
            self.resolve_notice(NoticeKey::SignIn(original));
        }
        self.account_ui.logins.push(Login::new(provider, key, home));
        task
    }

    /// Forgets a pending sign-in through the selected daemon. Its home and
    /// any interrupted-removal history remain available for explicit recovery.
    pub(super) fn discard_home(&self, key: uuid::Uuid, provider: Provider) -> Task<Message> {
        self.discard_home_via(key, provider, remote_lifecycle::<Settled>)
    }

    pub(super) fn discard_home_via(
        &self,
        key: uuid::Uuid,
        provider: Provider,
        request: impl FnOnce(account::remote::Operation) -> Result<Settled, RequestError>
        + Send
        + 'static,
    ) -> Task<Message> {
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                abandon_home(provider, key, request).map(Settled::Abandoned)
            })
            .await
            .map_err(|error| RequestError::Failed(error.to_string()))
            .and_then(|result| result);
            Message::AccountUi(Action::LoginSettled {
                key,
                result: result.map(Box::new),
            })
        })
    }

    /// Asks the home of every sign-in whose terminal has ended - or whose
    /// card was closed - who it is signed in as.
    pub(super) fn check_logins(&mut self) -> Task<Message> {
        let now = now_ms();
        // A save or discard that is due is sent again as it stands; the
        // home's answer it acted on still holds.
        let due = self
            .account_ui
            .logins
            .iter_mut()
            .filter(|login| {
                matches!(
                    login.phase,
                    LoginPhase::SaveWaiting | LoginPhase::DiscardWaiting
                ) && login.next_check <= now
            })
            .map(|login| {
                let discard = login.phase == LoginPhase::DiscardWaiting;
                login.phase = if discard {
                    LoginPhase::Discarding
                } else {
                    LoginPhase::Settling
                };
                (
                    login.key,
                    login.provider,
                    discard,
                    login.duplicate_of.clone(),
                )
            })
            .collect::<Vec<_>>();
        let resent = Task::batch(due.into_iter().map(|(key, provider, discard, duplicate)| {
            match (discard, duplicate) {
                (true, _) => self.discard_home(key, provider),
                (false, Some(existing)) => {
                    cosmic::task::future(abandon_duplicate(provider, key, existing))
                }
                // Only a remote save is refused with no duplicate:
                // a local save registers without asking the daemon, and
                // the abandon of its duplicate is remembered above.
                (false, None) => register_remote(provider, key),
            }
        }));
        Task::batch([resent, self.check_waiting_logins(now)])
    }

    pub(super) fn check_waiting_logins(&mut self, now: Millis) -> Task<Message> {
        let moved_on: Vec<_> = self
            .account_ui
            .logins
            .iter()
            .enumerate()
            .filter(|(_, login)| self.sign_in_moved_on(login))
            .map(|(index, login)| (index, login.key))
            .collect();
        for (index, key) in moved_on {
            self.account_ui.logins[index].wait_again();
            self.resolve_notice(NoticeKey::SignIn(key));
        }
        let mut ended = Vec::new();
        let mut unwatched = Vec::new();
        for login in self
            .account_ui
            .logins
            .iter()
            .filter(|login| login.phase == LoginPhase::Waiting && login.next_check <= now)
        {
            let Some(card) = self.sign_in_card(login.provider, &login.home) else {
                ended.push(login.key);
                continue;
            };
            let on_screen = self.workspace.order().any(|id| id == card);
            match self.cards.get(&card) {
                Some(CardRuntime::Failed(_)) => ended.push(login.key),
                // A card on the strip on screen follows its terminal.
                Some(CardRuntime::Terminal(_) | CardRuntime::Completed) if on_screen => {
                    if self.ended_terminal(card).is_some() {
                        ended.push(login.key);
                    }
                }
                // A card off the strip hibernates, and one not hydrated yet
                // has not started watching: either keeps whatever it last saw.
                // What it saw end has ended; otherwise the daemon is asked -
                // once it has taken the terminal on, since until then it has
                // nothing to say about it.
                _ => {
                    if self.ended_terminal(card).is_some() {
                        ended.push(login.key);
                    } else if let Some(CardState {
                        kind: CardKind::Terminal(session),
                        ..
                    }) = self.card_state(card)
                        && let Some(proof) = session.continuity.live_proof()
                    {
                        unwatched.push((login.key, session.id, proof));
                    }
                }
            }
        }
        let ask = if unwatched.is_empty()
            || self.account_ui.asking_host
            || self.account_ui.next_host_check > now
        {
            Task::none()
        } else {
            self.account_ui.asking_host = true;
            self.account_ui.next_host_check = now + HOST_CHECK;
            cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || ended_on_host(&unwatched))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                Message::AccountUi(Action::LoginsEnded(result))
            })
        };
        let verify = ended
            .into_iter()
            .map(|key| self.verify_login(key))
            .collect::<Vec<_>>();
        Task::batch(verify.into_iter().chain([ask]))
    }

    /// Closes a sign-in card that is not on the strip on screen, which has
    /// no card close to run: the daemon closes its terminal - a no-op for
    /// one that has ended - and the card is then retired.
    pub(super) fn close_offstrip_sign_in(
        &mut self,
        card: CardId,
        requested: bool,
    ) -> Task<Message> {
        let hosted = match self.card_state(card) {
            Some(CardState {
                kind: CardKind::Terminal(session),
                ..
            }) => session
                .continuity
                .live_proof()
                .map(|proof| (session.clone(), proof)),
            _ => None,
        };
        let Some((source, proof)) = hosted else {
            // Ended already, or never taken on by the daemon: nothing runs.
            return Task::batch([self.retire_offstrip_card(card), self.check_logins()]);
        };
        let terminal = source.id;
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || stop_hosted(terminal, &proof))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::AccountUi(Action::OffstripClosed {
                card,
                requested,
                source: Box::new(source),
                result,
            })
        })
    }

    /// Closes the card of a sign-in that has settled: its terminal has said
    /// all it had to.
    pub(super) fn close_settled_sign_in(
        &mut self,
        provider: Provider,
        home: &Path,
    ) -> Task<Message> {
        match self.sign_in_card(provider, home) {
            Some(card) if !self.workspace.order().any(|id| id == card) => {
                self.close_offstrip_sign_in(card, false)
            }
            Some(card)
                if self.ended_terminal(card).is_some()
                    || matches!(self.cards.get(&card), Some(CardRuntime::Failed(_))) =>
            {
                cosmic::task::message(Message::CloseCard(card))
            }
            _ => Task::none(),
        }
    }

    pub(super) fn verify_login(&mut self, key: uuid::Uuid) -> Task<Message> {
        let asked_of = self
            .account_ui
            .logins
            .iter()
            .find(|login| login.key == key)
            .and_then(|login| self.sign_in_card(login.provider, &login.home))
            .filter(|card| !matches!(self.cards.get(card), Some(CardRuntime::Failed(_))))
            .and_then(|card| sign_in_terminal(self.card_state(card)));
        let browser_terminal = self.account_ui.logins.iter()
            .find(|login| login.key == key)
            .and_then(|login| self.sign_in_card(login.provider, &login.home))
            .and_then(|card| match self.card_state(card).map(|state| &state.kind) {
                Some(CardKind::Terminal(session)) if account::login::is_codex_browser(&session.launch) => {
                    let blocked = matches!(self.cards.get(&card), Some(CardRuntime::Failed(error)) if account::login::callback_failed(error));
                    Some((session.id, blocked))
                }
                _ => None,
            });
        let Some(login) = self
            .account_ui
            .logins
            .iter_mut()
            .find(|login| login.key == key)
        else {
            return Task::none();
        };
        login.phase = LoginPhase::Verifying;
        login.asked_of = asked_of;
        if browser_terminal.is_some_and(|(_, blocked)| blocked) {
            login.phase = LoginPhase::CallbackBlocked;
            self.resolve_notice(NoticeKey::SignIn(key));
            return Task::none();
        }
        if !std::mem::take(&mut login.after_busy) {
            login.attempts += 1;
        }
        // What a save found last time is asked afresh.
        login.duplicate_of = None;
        let account = login.account();
        cosmic::task::future(async move {
            // The daemon is asked only what the terminal said went wrong. One
            // that cannot answer leaves that unread; the home is still asked.
            let mut unread = None;
            if let Some((terminal, _)) = browser_terminal {
                let blocked =
                    tokio::task::spawn_blocking(move || callback_failed_on_host(terminal))
                        .await
                        .map_err(|error| error.to_string())
                        .and_then(|result| result);
                match blocked {
                    Ok(true) => return Message::AccountUi(Action::LoginCallbackBlocked(key)),
                    Ok(false) => {}
                    Err(error) => unread = Some(error),
                }
            }
            // No cache: the answer is about a home no other window knows.
            let outcome = if crate::device::is_remote() {
                let asked = tokio::task::spawn_blocking(move || {
                    match crate::device_service::request_unless_busy(
                        crate::device_service::Operation::AccountProbe {
                            account,
                            force: true,
                        },
                    )? {
                        crate::device_service::Reply::AccountProbe(value) => {
                            serde_json::from_value(value)
                                .map_err(|error| RequestError::Failed(error.to_string()))
                        }
                        _ => Err(RequestError::Failed(
                            "The device didn't confirm the sign-in.".into(),
                        )),
                    }
                })
                .await
                .map_err(|error| RequestError::Failed(error.to_string()))
                .and_then(|result| result);
                match asked {
                    Ok(outcome) => outcome,
                    Err(RequestError::Refused(Refusal::Busy)) => {
                        return Message::AccountUi(Action::LoginRefusedBusy(key));
                    }
                    Err(error) => Outcome::Failed(error.to_string().into()),
                }
            } else {
                probe::run(account, None, true).await
            };
            Message::AccountUi(Action::LoginVerified {
                key,
                outcome: with_callback_unread(unread, outcome),
            })
        })
    }

    pub(super) fn login_verified(&mut self, key: uuid::Uuid, outcome: Outcome) -> Task<Message> {
        let outcome = match outcome {
            Outcome::Answered {
                ref identity,
                ref snapshot,
                ..
            } if identity.is_some() && snapshot.status == UsageStatus::NeedsLogin => {
                // The CLI can retain an identity after its credentials have
                // expired. Keep the configured home pending and retry rather
                // than register it or mistake this for a cancelled sign-in.
                Outcome::Failed("This account's sign-in expired. Sign in again.".into())
            }
            outcome => outcome,
        };
        let now = now_ms();
        let Some(index) = self
            .account_ui
            .logins
            .iter()
            .position(|login| login.key == key && login.phase == LoginPhase::Verifying)
        else {
            return Task::none();
        };
        let login = &self.account_ui.logins[index];
        let started_over = self.sign_in_started_over(login);
        // Its tab offers to try again unless its program said that it worked.
        let retryable = self
            .sign_in_card(login.provider, &login.home)
            .is_some_and(|card| !self.sign_in_finished(card));
        let login = &mut self.account_ui.logins[index];
        let (identity, snapshot) = match outcome {
            Outcome::Answered {
                identity, snapshot, ..
            } => (identity, snapshot),
            // A CLI that cannot say who it signed in as right now is asked
            // again a little later. A login that cannot be confirmed at all
            // is neither added nor thrown away: it stays pending, and its row
            // offers to ask again.
            outcome @ (Outcome::Failed(_) | Outcome::Busy) => {
                // The answer was about a try that another has replaced.
                if started_over {
                    login.wait_again();
                    self.resolve_notice(NoticeKey::SignIn(key));
                    return Task::none();
                }
                if login.attempts < LOGIN_ATTEMPTS {
                    login.phase = LoginPhase::Waiting;
                    login.next_check = now + LOGIN_RETRY * Millis::from(login.attempts);
                    return Task::none();
                }
                let (provider, recovered) = (login.provider, login.recovered);
                // A sign-in left over from an earlier run is taken up quietly,
                // and left for a later start, unless this run already said
                // something about it: that report would still claim cagents is
                // trying, so it gives way to this.
                if recovered && !self.notice_stands(NoticeKey::SignIn(key)) {
                    self.account_ui.logins.remove(index);
                    return Task::none();
                }
                self.account_ui.logins[index].phase = LoginPhase::Unconfirmed;
                let mut notice = TransientNotice::warning(
                    Raised::asked_if(!recovered),
                    format!(
                        "{} could not say which account signed in. Choose Try again to check once more.",
                        probe::cli_name(provider)
                    ),
                )
                .with_key(NoticeKey::SignIn(key));
                if let Outcome::Failed(failure) = outcome {
                    notice =
                        notice.with_details(self.account_ui.address_display.text(&failure.message));
                }
                self.status = Some(notice);
                return Task::none();
            }
        };
        let signed_in = probe::confirms_login(identity.as_ref(), snapshot.status);
        let provider = login.provider;
        if !signed_in {
            // A sign-in picked up from an earlier run may still be under way
            // in another window until it is old enough not to be.
            if login.recovered
                && now.saturating_sub(login.started_at)
                    < crate::account::home::ORPHAN_AGE.as_millis() as Millis
            {
                self.account_ui.logins.remove(index);
                // No longer this window's sign-in, so not its to report on.
                self.resolve_notice(NoticeKey::SignIn(key));
                return Task::none();
            }
            if started_over {
                login.wait_again();
            } else if retryable {
                login.phase = LoginPhase::Unfinished;
            } else {
                login.phase = LoginPhase::Discarding;
                return self.discard_home(key, provider);
            }
            // Its tab says what happened, or is trying again.
            self.resolve_notice(NoticeKey::SignIn(key));
            return Task::none();
        }
        login.phase = LoginPhase::Settling;
        if crate::device::is_remote() {
            return register_remote(provider, key);
        }
        let managed = registry::Registered {
            key,
            provider,
            linked_home: None,
            label: None,
            email: identity
                .as_ref()
                .and_then(|identity| identity.email.clone()),
            organization: identity
                .as_ref()
                .and_then(|identity| identity.organization.clone()),
            added_at: now,
        };
        let system = self.account_ui.system_identities();
        let store = self.account_ui.store.clone();
        let homes = self.account_ui.homes.clone();
        let fallback = self.account_ui.registry.clone();
        cosmic::task::future(async move {
            let registration_homes = homes.clone();
            let registered = match store.clone() {
                Some(store) => tokio::task::spawn_blocking(move || match registration_homes {
                    Some(homes) => store.register_pending(&homes, managed, &system),
                    None => store.update(|registry| registry.register(managed, &system)),
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string())),
                None => {
                    let mut registry = fallback;
                    let result = registry.register(managed, &system);
                    Ok((registry, result))
                }
            };
            let result = match registered {
                Ok((registry, Ok(()))) => Ok(Settled::Registered {
                    registry,
                    identity,
                    snapshot: Some(snapshot),
                }),
                // The same login twice would count one allowance twice.
                Ok((_, Err(existing))) => return abandon_duplicate(provider, key, existing).await,
                Err(error) => Err(RequestError::Failed(error)),
            };
            Message::AccountUi(Action::LoginSettled {
                key,
                result: result.map(Box::new),
            })
        })
    }

    /// The daemon refused the save or discard of the sign-in at `index`
    /// before doing anything. The same request is sent again soon without
    /// spending an attempt, and the warning is posted once while it waits.
    pub(super) fn login_refused(&mut self, index: usize, refusal: Refusal) {
        let login = &mut self.account_ui.logins[index];
        login.next_check = now_ms() + LOGIN_REFUSED_RETRY;
        let discarding = matches!(
            login.phase,
            LoginPhase::Discarding | LoginPhase::CallbackBlocked | LoginPhase::DiscardWaiting
        );
        login.phase = if discarding {
            LoginPhase::DiscardWaiting
        } else {
            LoginPhase::SaveWaiting
        };
        if std::mem::replace(&mut login.refusal_noticed, true) {
            return;
        }
        let (provider, key) = (login.provider.label(), login.key);
        let notice = if discarding {
            format!(
                "{}, so the unfinished {provider} sign-in was not discarded yet. cagents will try again.",
                refusal.cause()
            )
        } else {
            format!(
                "{}, so the new {provider} account was not saved yet. cagents will try again.",
                refusal.cause()
            )
        };
        self.status = Some(
            TransientNotice::warning(Raised::Background, notice).with_key(NoticeKey::SignIn(key)),
        );
    }

    pub(super) fn login_settled(
        &mut self,
        key: uuid::Uuid,
        result: Result<Settled, RequestError>,
    ) -> Task<Message> {
        // Only a sign-in with a save or discard in flight is waiting for this
        // reply; any other reply is stale.
        let Some(index) = self.account_ui.logins.iter().position(|login| {
            login.key == key
                && matches!(
                    login.phase,
                    LoginPhase::Settling | LoginPhase::Discarding | LoginPhase::CallbackBlocked
                )
        }) else {
            return Task::none();
        };
        if let Err(error) = &result {
            if let RequestError::Refused(refusal) = *error {
                // Refused before anything was done, so it is sent again soon,
                // as it stands, and costs none of the sign-in's attempts.
                self.login_refused(index, refusal);
                return Task::none();
            }
            let login = &mut self.account_ui.logins[index];
            login.refusal_noticed = false;
            let provider = login.provider.label();
            if matches!(
                login.phase,
                LoginPhase::Discarding | LoginPhase::CallbackBlocked
            ) {
                // The home already said nothing signed in, and a blocked
                // callback's card would only say so again, so the discard is
                // sent again as it stands, with growing pauses, up to
                // LOGIN_ATTEMPTS discards in all.
                login.discard_failures += 1;
                if login.discard_failures < LOGIN_ATTEMPTS {
                    login.phase = LoginPhase::DiscardWaiting;
                    login.next_check =
                        now_ms() + LOGIN_RETRY * Millis::from(login.discard_failures);
                    self.status = Some(
                        TransientNotice::warning(Raised::Background, format!(
                            "The unfinished {provider} sign-in could not be discarded yet. cagents will try again."
                        ))
                        .with_details(error.to_string())
                        .with_key(NoticeKey::SignIn(key)),
                    );
                    return Task::none();
                }
                if login.discard_cancelled_code {
                    login.phase = LoginPhase::DiscardFailed;
                    self.status = Some(
                        TransientNotice::error(Raised::asked_if(!login.recovered), format!(
                            "The unfinished {provider} sign-in could not be discarded. Retry from Accounts."
                        ))
                        .with_details(error.to_string())
                        .with_key(NoticeKey::SignIn(key)),
                    );
                    return Task::none();
                }
            } else if login.attempts < LOGIN_ATTEMPTS {
                // Registration can race the auth terminal exiting or lose an
                // RPC reply. Keep the pending login and retry verification;
                // daemon registration is idempotent for this exact key.
                login.phase = LoginPhase::Waiting;
                login.next_check = now_ms() + LOGIN_RETRY * Millis::from(login.attempts.max(1));
                // Each retry replaces the warning before it, and the save that
                // lands replaces it with the outcome.
                self.status = Some(
                    TransientNotice::warning(Raised::Background, format!(
                        "The new {provider} account could not be saved yet. cagents will try again."
                    ))
                    .with_details(error.to_string())
                    .with_key(NoticeKey::SignIn(key)),
                );
                return Task::none();
            } else {
                login.phase = LoginPhase::SaveFailed;
                self.status = Some(
                    TransientNotice::error(
                        Raised::asked_if(!login.recovered),
                        format!(
                            "The new {provider} account could not be saved. Choose Try again to save it."
                        ),
                    )
                    .with_details(error.to_string())
                    .with_key(NoticeKey::SignIn(key)),
                );
                return Task::none();
            }
        }
        let login = self.account_ui.logins.remove(index);
        match result {
            Ok(Settled::Registered {
                registry,
                identity,
                snapshot,
            }) => {
                self.account_ui.set_registry(registry);
                let id = login.account().id();
                let now = now_ms();
                let name = identity
                    .as_ref()
                    .and_then(|identity| identity.email.as_deref())
                    .map(|email| self.account_ui.display_address(email).into_owned())
                    .unwrap_or_else(|| {
                        format!(
                            "{} {} account",
                            article(login.provider, true),
                            login.provider.label()
                        )
                    });
                if let Some(state) = self.account_ui.account_mut(&id) {
                    state
                        .probe
                        .registered_login(identity, snapshot.map(|snapshot| *snapshot), now);
                }
                let mut added = format!("{name} was added.");
                if login.provider == Provider::Antigravity {
                    added.push(' ');
                    added.push_str(ANTIGRAVITY_TELEMETRY_NOTE);
                }
                self.status = Some(
                    TransientNotice::success(Raised::asked_if(!login.recovered), added)
                        .with_key(NoticeKey::SignIn(key)),
                );
                self.close_settled_sign_in(login.provider, &login.home)
            }
            Ok(Settled::Duplicate { existing, registry }) => {
                if let Some(registry) = registry {
                    self.account_ui.set_registry(registry);
                }
                // Whatever is said here replaces what was said while saving.
                self.resolve_notice(NoticeKey::SignIn(key));
                let state = self.account_ui.account(&existing);
                let name = state.map_or_else(
                    || "an account you already have".into(),
                    |state| self.account_ui.display_name(state),
                );
                // This sign-in doesn't reach the listed account's own home,
                // so one that needs it still does.
                let lapsed = state.and_then(|state| self.account_ui.sign_in_lapsed(state));
                let (message, notice_key) = match lapsed {
                    Some(lapsed) => (
                        format!(
                            "{name} is already in cagents, but {}. Choose Sign in again to use it.",
                            match lapsed {
                                SignInLapsed::SignedOut => "signed out",
                                SignInLapsed::OtherLogin => "now signed in to a different login",
                            }
                        ),
                        NoticeKey::AccountSignIn(existing),
                    ),
                    None => (
                        format!("That login is already added as {name}."),
                        NoticeKey::SignIn(key),
                    ),
                };
                self.status = Some(
                    TransientNotice::warning(Raised::asked_if(!login.recovered), message)
                        .with_key(notice_key),
                );
                self.close_settled_sign_in(login.provider, &login.home)
            }
            Ok(Settled::Abandoned(registry)) => {
                if let Some(registry) = registry {
                    self.account_ui.set_registry(registry);
                }
                // Nothing is left to save, so an earlier retry warning is moot.
                self.resolve_notice(NoticeKey::SignIn(key));
                // Its program said that it worked, or its home did a moment
                // ago, so nothing else says that no account came of it.
                if login.phase == LoginPhase::Settling
                    || self
                        .sign_in_card(login.provider, &login.home)
                        .is_some_and(|card| self.sign_in_finished(card))
                {
                    self.status = Some(
                        TransientNotice::warning(
                            Raised::asked_if(!login.recovered),
                            format!(
                                "Signing in to {} didn't finish, so no account was added. Choose Add account to try again.",
                                sign_in_name(login.provider)
                            ),
                        )
                        .with_key(NoticeKey::SignIn(key)),
                    );
                }
                self.close_settled_sign_in(login.provider, &login.home)
            }
            // Only a discard is given up; a save that failed keeps its row.
            Err(error) => {
                self.status = Some(
                    TransientNotice::error(
                        Raised::asked_if(!login.recovered),
                        format!(
                            "The unfinished {} sign-in could not be discarded.",
                            login.provider.label()
                        ),
                    )
                    .with_details(error.to_string())
                    .with_key(NoticeKey::SignIn(key)),
                );
                Task::none()
            }
        }
    }

    /// Uses the same scoped daemon lifecycle operation on this device and
    /// remote devices. It keeps all files and still requires the daemon's
    /// live-owner reservation. A managed Claude or Codex account is archived
    /// instead, by [`Self::archive_account`].
    pub(super) fn remove_account(&mut self, id: AccountId) -> Task<Message> {
        self.remove_account_via(id, remote_lifecycle::<(Registry, Option<String>)>)
    }

    pub(super) fn remove_account_via(
        &mut self,
        id: AccountId,
        request: impl FnOnce(
            account::remote::Operation,
        ) -> Result<(Registry, Option<String>), RequestError>
        + Send
        + 'static,
    ) -> Task<Message> {
        self.account_ui.table.close_popups();
        if self
            .account_ui
            .account(&id)
            .is_none_or(|state| state.account.registry_key().is_none())
            || !self.account_ui.removing.insert(id.clone())
        {
            return Task::none();
        }
        self.account_ui.table.neighbour = table::neighbour(&self.account_ui, &id);
        cosmic::task::future(async move {
            let remove_id = id.clone();
            let result = tokio::task::spawn_blocking(move || {
                request(account::remote::Operation::Remove { id: remove_id })
            })
            .await
            .map_err(|error| RequestError::Failed(error.to_string()))
            .and_then(|result| result);
            Message::AccountUi(Action::Removed {
                id,
                result: result.map(Box::new),
            })
        })
    }

    /// Asks the daemon how many saved chats the account being removed has,
    /// where they are the person's to place.
    fn count_saved_chats(&mut self, id: AccountId) -> Task<Message> {
        let table = &mut self.account_ui.table;
        table.confirm_chats = table::SavedChats::default();
        table.confirm_copy_to = None;
        if !self
            .account_ui
            .account(&id)
            .is_some_and(|state| state.account.can_archive())
        {
            return Task::none();
        }
        cosmic::task::future(async move {
            let counted = id.clone();
            let result = tokio::task::spawn_blocking(move || {
                remote_lifecycle(account::remote::Operation::RemovalPlan { id: counted })
            })
            .await
            .map_err(|error| RequestError::Failed(error.to_string()))
            .and_then(|result| result);
            Message::AccountUi(Action::RemovalPlanned { id, result })
        })
    }

    /// Signs a managed account out and archives it, after copying its saved
    /// chats where the question says to. Also finishes a sign-out that was
    /// interrupted, whose chats are copied already.
    fn archive_account(&mut self, id: AccountId) -> Task<Message> {
        self.archive_account_via(id, remote_lifecycle)
    }

    pub(super) fn archive_account_via(
        &mut self,
        id: AccountId,
        request: impl FnOnce(
            account::remote::Operation,
        ) -> Result<account::remote::Archived, RequestError>
        + Send
        + 'static,
    ) -> Task<Message> {
        let table = &mut self.account_ui.table;
        let asked = table.confirm_remove.as_ref() == Some(&id);
        let move_to = table.confirm_copy_to.take().filter(|_| asked);
        table.close_popups();
        let state = &mut self.account_ui;
        if state.account(&id).is_none() || !state.removing.insert(id.clone()) {
            return Task::none();
        }
        state.table.neighbour = table::neighbour(state, &id);
        let copied_to = move_to
            .as_ref()
            .and_then(|target| state.account(target))
            .map(|target| state.referred_name(target));
        cosmic::task::future(async move {
            let archived = id.clone();
            let result = tokio::task::spawn_blocking(move || {
                request(account::remote::Operation::Archive {
                    id: archived,
                    move_to,
                })
            })
            .await
            .map_err(|error| RequestError::Failed(error.to_string()))
            .and_then(|result| result);
            Message::AccountUi(Action::Archived {
                id,
                copied_to,
                result,
            })
        })
    }

    /// The account of `provider` with the most to spare, where the reader
    /// leaves the choice to cagents: the provider has no default account and
    /// the pane's project chose none.
    pub(in crate::app) fn most_to_spare(&self, provider: Provider) -> Option<&forecast::NextUp> {
        if !self.account_ui.registry.automatic(provider) || self.project_decides(provider) {
            return None;
        }
        self.account_ui
            .forecasts
            .next_up
            .get(&provider)
            .filter(|next| self.still_takes_work(&next.account))
    }

    /// The account cagents would put the next chat of `provider` on, where
    /// the reader leaves the choice to it.
    pub(super) fn automatic_lead(&self, provider: Provider) -> Option<&AccountId> {
        let state = &self.account_ui;
        state
            .leads
            .get(&provider)
            .filter(|id| state.registry.automatic(provider) && self.still_takes_work(id))
    }

    /// Whether work can still start on an account ranked a tick ago at most:
    /// it may have been archived or found in conflict since.
    fn still_takes_work(&self, id: &AccountId) -> bool {
        let state = &self.account_ui;
        state.account(id).is_some_and(|account| {
            table::listed(state, account)
                && state.listed(account)
                && state.login_conflict(account).is_none()
        })
    }

    /// The account of `provider` the pane's project chose for its own work.
    pub(super) fn pane_project_account(&self, provider: Provider) -> Option<Account> {
        let (_, _, repository) = self.accounts_project()?;
        self.project_account(provider, repository)
    }

    /// Whether the pane's project chose an account of `provider` for its own
    /// work, which then starts there whatever is chosen outside it.
    pub(super) fn project_decides(&self, provider: Provider) -> bool {
        self.accounts_project().is_some_and(|(_, _, repository)| {
            self.account_ui
                .registry
                .project_choice(repository, provider)
                .is_some()
        })
    }

    /// Which of `provider`'s accounts new work started from the pane's
    /// project, or outside one, starts on, and whether the reader chose it
    /// or cagents does. Where the project's own choice decides, which the
    /// pane tags "This project", only the reader's default is left to name.
    pub(in crate::app) fn starts_new_work(&self, provider: Provider) -> Option<StartsNewWork> {
        let starts = self.account_ui.starts_new_work(provider, now_ms())?;
        if self.project_decides(provider) {
            starts.default_only()
        } else {
            Some(starts)
        }
    }

    /// The account `provider` starts new work on outside a project now.
    pub(in crate::app) fn default_account(&self, provider: Provider) -> Account {
        self.account_ui.new_work_account(provider, now_ms())
    }

    /// Whether a new conversation of `provider` launched as `recipe` has
    /// another account the daemon could route it to while the one it shows is
    /// out. OMP keeps its own logins.
    pub(in crate::app) fn routes_new_chat(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> bool {
        provider != Provider::Omp
            && self.account_ui.another_account(
                &self
                    .chat_account(provider, recipe)
                    .and_then(|shown| self.known_account(&shown))
                    .unwrap_or_else(|| self.account_ui.chosen_account(provider)),
            )
    }

    /// Whether no account of `provider` was chosen for the project that
    /// holds `directory`.
    pub(in crate::app) fn project_leaves_account(
        &self,
        provider: Provider,
        directory: &Path,
    ) -> bool {
        self.project_for_directory(directory)
            .is_none_or(|(_, _, repository)| {
                self.account_ui
                    .registry
                    .project_choice(repository, provider)
                    .is_none()
            })
    }

    /// Whose choice says where a conversation launched as `recipe` goes while
    /// its account is out, or None where it goes on under any other.
    pub(in crate::app) fn account_held_by(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Option<HeldBy> {
        let registry = &self.account_ui.registry;
        let account = self
            .running_account(provider, recipe)
            .and_then(|choice| self.account_ui.account(&choice.id))
            .map(|state| &state.account);
        let recorded = Hold::recorded(recipe);
        // Every composer drawn asks, so its project is looked for only
        // where some project has an account of its own.
        if registry.projects_choose(provider)
            && let Some((_, _, repository)) = self
                .project_for_directory(&recipe.working_directory)
                .filter(|(_, _, repository)| {
                    registry.project_choice(repository, provider).is_some()
                })
        {
            return Some(
                if account.is_some_and(|account| registry.is_project_default(repository, account)) {
                    HeldBy::Project
                } else if recorded == Some(Hold::Pinned) {
                    HeldBy::Conversation
                } else {
                    HeldBy::ProjectElsewhere
                },
            );
        }
        match registry.hold(provider, account, recorded) {
            Hold::Preferred => None,
            Hold::Pinned => Some(HeldBy::Conversation),
        }
    }

    /// Where a conversation launched as `recipe` can go on once its account
    /// is out.
    pub(in crate::app) fn account_reach(&self, provider: Provider, recipe: &LaunchRecipe) -> Reach {
        match self.account_held_by(provider, recipe) {
            None => Reach::Anywhere,
            Some(HeldBy::ProjectElsewhere) => self
                .project_for_directory(&recipe.working_directory)
                .and_then(|(_, _, repository)| {
                    self.account_ui.registry.fixed_account(
                        repository,
                        provider,
                        self.account_ui.homes.as_ref(),
                    )
                })
                .map_or(Reach::Stays, Reach::Only),
            Some(HeldBy::Conversation | HeldBy::Project) => Reach::Stays,
        }
    }

    /// Whether work on `current` has another listed account it could go to,
    /// whatever that one has left.
    pub(in crate::app) fn another_account(&self, current: &Account) -> bool {
        self.account_ui.another_account(current)
    }

    /// Keep an account until the provider reports exhaustion. Alternatives
    /// need current successful quota evidence and a nonconflicting identity.
    #[cfg(test)]
    pub(in crate::app) fn automatic_account(&self, current: &Account) -> Option<Account> {
        self.account_ui.automatic_alternate(current, now_ms())
    }

    pub(in crate::app) fn routing_account_blocked(&self, current: &Account) -> bool {
        self.account_ui.routing_blocked(current, now_ms())
    }

    /// [`Self::routing_account_blocked`] for a conversation that found its
    /// sign-in to work at `signed_in`, which is newer than a reading from
    /// before it that says signed out.
    pub(in crate::app) fn routing_account_blocked_since(
        &self,
        current: &Account,
        signed_in: Option<Millis>,
    ) -> bool {
        let superseded = || {
            let now = now_ms();
            self.account_ui.account(&current.id()).is_some_and(|state| {
                self.account_ui.signed_out(state, now)
                    && state
                        .probe
                        .snapshot()
                        .zip(signed_in)
                        .is_some_and(|(snapshot, at)| snapshot.observed_at <= at)
            })
        };
        self.routing_account_blocked(current) && !superseded()
    }

    /// Reads the account `id` again where it was last read as signed out.
    pub(in crate::app) fn reread_signed_out_account(&mut self, id: &AccountId) -> Task<Message> {
        let now = now_ms();
        if !self
            .account_ui
            .account(id)
            .is_some_and(|state| self.account_ui.signed_out(state, now))
        {
            return Task::none();
        }
        self.probe_account(id, Trigger::Fallback, now)
            .unwrap_or_else(Task::none)
    }

    /// The account a conversation on `model` moves to from `current`, `only`
    /// to that one where its project has it chosen.
    pub(in crate::app) fn available_routing_account(
        &self,
        current: &Account,
        only: Option<&AccountId>,
        model: Option<&str>,
    ) -> Option<Account> {
        self.account_ui
            .available_alternate(current, only, model, now_ms())
    }

    /// Why a conversation on `model` can't leave `current`, once no account
    /// was found for it.
    pub(in crate::app) fn no_alternate_note(
        &self,
        current: &Account,
        only: Option<&AccountId>,
        model: Option<&str>,
    ) -> &'static str {
        if only.is_some() {
            account::routing::NO_PROJECT_ALTERNATE
        } else if model.is_some_and(|model| {
            self.account_ui
                .passed_over_for_model(current, model, now_ms())
        }) {
            account::routing::NO_ALTERNATE_LISTS_MODEL
        } else {
            account::routing::NO_ALTERNATE
        }
    }

    pub(in crate::app) fn routing_account_available(&self, account: &Account) -> bool {
        self.account_ui.account(&account.id()).is_some_and(|state| {
            state.account == *account
                && self.account_ui.listed(state)
                && self.account_ui.usage_available_for_routing(state, now_ms())
        })
    }

    pub(in crate::app) fn routing_account_listed(&self, account: &Account) -> bool {
        self.account_ui
            .account(&account.id())
            .is_some_and(|state| state.account == *account && self.account_ui.listed(state))
    }

    pub(in crate::app) fn listed_provider_account(
        &self,
        provider: Provider,
        id: &AccountId,
    ) -> Option<Account> {
        self.account_ui
            .account(id)
            .filter(|state| state.account.provider == provider && self.account_ui.listed(state))
            .map(|state| state.account.clone())
    }

    pub(in crate::app) fn listed_accounts(
        &self,
        provider: Provider,
    ) -> impl Iterator<Item = &Account> {
        self.account_ui.of(provider).map(|state| &state.account)
    }

    /// Changes which accounts are chosen, as a saved choice does.
    #[cfg(test)]
    pub(in crate::app) fn choose_accounts_for_test(&mut self, change: impl FnOnce(&mut Registry)) {
        let mut registry = self.account_ui.registry.clone();
        change(&mut registry);
        self.account_ui.set_registry(registry);
    }

    /// While Send checks stale backups, prefer the first confirmed account in
    /// the account list. Report whether an earlier account is still checking.
    pub(in crate::app) fn routing_alternate_in_order(
        &self,
        current: &Account,
        only: Option<&AccountId>,
        model: Option<&str>,
        remaining: &BTreeSet<AccountId>,
        confirmed_before_timeout: Option<&BTreeSet<AccountId>>,
    ) -> Option<(Account, bool)> {
        let now = now_ms();
        let mut earlier_pending = false;
        for candidate in self
            .account_ui
            .alternates_offering(current, only, model, now)
        {
            if confirmed_before_timeout.is_none_or(|ids| ids.contains(&candidate.id))
                && self.account_ui.usage_available_for_routing(candidate, now)
            {
                return Some((candidate.account.clone(), earlier_pending));
            }
            earlier_pending |= remaining.contains(&candidate.id);
        }
        None
    }

    /// The project of the longest listed worktree or repository root holding
    /// `directory`. New chats on screen ask on every frame, and the resume
    /// picker for every conversation.
    pub(in crate::app) fn project_holding(&self, directory: &Path) -> Option<&SidebarProject> {
        let listed = self.listed_worktree_holding(directory);
        self.sidebar_model
            .projects
            .iter()
            .filter_map(|project| {
                let worktree = listed
                    .filter(|(owner, _)| owner.id == project.id)
                    .map(|(_, worktree)| worktree.path.as_path());
                [project.repository.as_path(), project.primary_worktree()]
                    .into_iter()
                    .chain(worktree)
                    .filter(|root| directory.starts_with(root))
                    .map(|root| root.components().count())
                    .max()
                    .map(|depth| (depth, project))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, project)| project)
    }

    /// The id, name and repository of [`Self::project_holding`].
    pub(in crate::app) fn project_for_directory(
        &self,
        directory: &Path,
    ) -> Option<(ProjectId, &str, &Path)> {
        self.project_holding(directory).map(|project| {
            (
                project.id,
                project.name.as_str(),
                project.repository.as_path(),
            )
        })
    }

    /// The name of the project holding `directory`, and the roots its work
    /// runs in: its repository and every worktree it has.
    pub(in crate::app) fn project_roots(&self, directory: &Path) -> Option<(String, Vec<PathBuf>)> {
        let project = self.project_holding(directory)?;
        let roots = std::iter::once(project.repository.clone())
            .chain(
                Some(project.primary_worktree())
                    .filter(|primary| *primary != project.repository)
                    .map(Path::to_path_buf),
            )
            .chain(
                project
                    .worktrees
                    .iter()
                    .map(|worktree| worktree.path.clone()),
            )
            .collect();
        Some((project.name.clone(), roots))
    }

    /// A channel owns its project even when its displayed workspace path is
    /// unavailable or has changed. The Accounts pane uses the selected scope,
    /// then falls back to the worktree path when no channel is selected.
    pub(in crate::app) fn accounts_project(&self) -> Option<(ProjectId, &str, &Path)> {
        if let Some(channel) = self.durable.active_channel
            && let Some(project_id) = self
                .durable
                .channels
                .iter()
                .find(|entry| entry.id == channel)
                .map(|entry| entry.project_id)
            && let Some(project) = self.sidebar_model.project(project_id)
        {
            return Some((
                project.id,
                project.name.as_str(),
                project.repository.as_path(),
            ));
        }
        self.active_workspace
            .as_deref()
            .and_then(|directory| self.project_for_directory(directory))
    }

    /// The account `provider` starts new work in `directory` on now: its
    /// project's own, whatever is left of it, or the one new work starts on
    /// outside a project.
    pub(in crate::app) fn default_account_for_directory(
        &self,
        provider: Provider,
        directory: &Path,
    ) -> Account {
        match self.project_for_directory(directory) {
            Some((_, _, repository)) => self
                .project_account(provider, repository)
                .unwrap_or_else(|| self.default_account(provider)),
            None => self.default_account(provider),
        }
    }

    /// The account that work saved for later in the project at `repository`
    /// has where nobody chose one for it: the project's own or the reader's
    /// default, even while that is out, or the one cagents would choose now.
    pub(in crate::app) fn lasting_account_for_repository(
        &self,
        provider: Provider,
        repository: &Path,
    ) -> Account {
        self.project_account(provider, repository)
            .unwrap_or_else(|| {
                if self.account_ui.registry.automatic(provider) {
                    self.default_account(provider)
                } else {
                    self.account_ui.chosen_account(provider)
                }
            })
    }

    /// The account the project at `repository` chose for `provider`.
    pub(in crate::app) fn project_account(
        &self,
        provider: Provider,
        repository: &Path,
    ) -> Option<Account> {
        let account = self.account_ui.registry.fixed_account(
            repository,
            provider,
            self.account_ui.homes.as_ref(),
        )?;
        Some(self.known_account(&account.id()).unwrap_or(account))
    }

    /// The account named `id`, if it is still known.
    pub(in crate::app) fn known_account(&self, id: &AccountId) -> Option<Account> {
        self.account_ui
            .account(id)
            .map(|state| state.account.clone())
    }

    /// What the reader calls the known account `id`, as its pickers name it.
    pub(in crate::app) fn account_label(&self, id: &AccountId) -> Option<String> {
        self.account_ui
            .account(id)
            .map(|state| self.account_ui.display_name(state))
    }

    /// The account a conversation launched as `recipe` runs on, if it is
    /// one cagents knows.
    pub(in crate::app) fn chat_account(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Option<AccountId> {
        self.running_account(provider, recipe)
            .map(|account| account.id.clone())
    }

    pub(in crate::app) fn chat_account_is_listed(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> bool {
        self.running_account(provider, recipe)
            .is_some_and(|account| account.listed)
    }

    pub(in crate::app) fn resume_account_label(&self, session: &crate::chat::Session) -> String {
        self.running_account(session.launch.provider, &session.launch.recipe)
            .map_or_else(
                || "Original account".into(),
                |account| account.label.clone(),
            )
    }

    /// What the reader calls the account a conversation launched as `recipe`
    /// runs on, as its composer's account picker names it.
    pub(in crate::app) fn chat_account_name(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Option<&str> {
        self.running_account(provider, recipe)
            .map(|account| account.label.as_str())
    }

    /// The account a conversation launched as `recipe` runs on, by the home
    /// its recipe points the provider's CLI at, if it is one cagents knows.
    pub(super) fn running_account(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Option<&Choice> {
        let offered = self
            .account_ui
            .choices(self.settings.account_usage_display)
            .0
            .get(&provider)?;
        offered
            .running(recipe)
            .map(|index| &offered.accounts[index])
    }

    /// The accounts a conversation launched as `recipe` could run on, for
    /// its composer's picker, or `None` where there is nothing to choose
    /// between and nothing worth naming: one account, and it is the system
    /// default.
    pub(in crate::app) fn chat_accounts(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Option<ChatAccounts<'_>> {
        self.chat_accounts_for_model(provider, recipe, None)
    }

    /// Like [`Self::chat_accounts`], showing the special pool's gauge when
    /// an Antigravity conversation runs on a third-party model (Claude or GPT).
    pub(in crate::app) fn chat_accounts_for_model(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
        model: Option<&str>,
    ) -> Option<ChatAccounts<'_>> {
        // Only a provider with accounts cagents can tell apart has a choice.
        let offered = self
            .account_ui
            .choices(self.settings.account_usage_display)
            .0
            .get(&provider)?;
        let running = offered.running(recipe);
        let current = running.map(|index| &offered.accounts[index]);
        let shown = offered.present
            + usize::from(current.is_some_and(|current| current.listed && !current.present));
        let choosable =
            !(shown == 0 || (shown < 2 && current.is_some_and(|current| current.system)));
        // A sole account has nothing to choose, but its usage still stands
        // where the account would.
        let third_party = account::AllowanceFocus::for_model(provider, model)
            == account::AllowanceFocus::AntigravityThirdParty;
        let gauge = current.and_then(|current| {
            if third_party {
                current
                    .third_party_gauge
                    .as_ref()
                    .or(current.gauge.as_ref())
            } else {
                current.gauge.as_ref()
            }
        });
        if !choosable && gauge.is_none() {
            return None;
        }
        let held = self.account_held_by(provider, recipe);
        Some(ChatAccounts {
            current: current.map_or("Other home", |current| current.label.as_str()),
            gauge,
            choosable,
            choices: AccountChoices {
                accounts: &offered.accounts,
                order: &offered.order,
                current: running,
                says_reset: self.settings.show_reset_countdown,
                forecasts: Some(&self.account_ui.forecasts),
            },
            held,
            rerouted: current
                .filter(|_| held.is_none())
                .and_then(|current| self.starts_new_work(provider)?.rerouted(&current.id)),
            movable: false,
            leaves: None,
        })
    }

    /// How many open conversations and terminals run on account `id`.
    pub(super) fn cards_on_account(&self, id: &AccountId) -> usize {
        let Some(state) = self.account_ui.account(id) else {
            return 0;
        };
        let provider = state.account.provider;
        self.durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .filter_map(|card| match &card.kind {
                CardKind::Chat(session) if session.launch.provider == provider => {
                    Some(&session.launch.recipe)
                }
                CardKind::Terminal(session) => Some(&session.launch),
                _ => None,
            })
            .filter(|recipe| {
                names_home(provider, recipe)
                    && self
                        .running_account(provider, recipe)
                        .is_some_and(|account| &account.id == id)
            })
            .count()
    }

    /// Whether a composer lists the accounts its conversation could run on.
    fn chat_account_choice_is_open(&self) -> bool {
        self.cards.values().any(
            |card| matches!(card, CardRuntime::Chat(runtime) if runtime.account_picker_is_open()),
        )
    }

    /// Whether a conversation on `provider` is open in some pane.
    pub(super) fn chat_open_on(&self, provider: Provider) -> bool {
        self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Chat(session) if session.launch.provider == provider)
        })
    }

    /// The account new chats were asked to start on, unless its login can't
    /// be told apart from another's, which a notice then explains.
    fn account_to_start_on(&mut self, id: &AccountId) -> Option<Account> {
        let state = self.account_ui.account(id)?;
        let Some(conflict) = self.account_ui.login_conflict(state) else {
            return Some(state.account.clone());
        };
        let message = format!(
            "New chats can't start on {}. {}",
            self.account_ui.referred_name(state),
            conflict.detail()
        );
        self.status = Some(TransientNotice::warning(Raised::Asked, message));
        None
    }

    /// The per-provider default choices the settings pane offers.
    pub(in crate::app) fn default_account_choices(&self) -> Vec<(Provider, Vec<DefaultChoice>)> {
        let state = &self.account_ui;
        Account::PROVIDERS
            .into_iter()
            .filter(|provider| state.uses(*provider))
            .map(|provider| {
                let mut choices: Vec<_> = state
                    .of(provider)
                    .filter(|account| {
                        // The default is always listed, so the choice shows
                        // what new conversations actually start on.
                        account.usage().present
                            || !account.account.is_system()
                            || state.registry.is_default(&account.account)
                    })
                    .map(|account| DefaultChoice {
                        id: account.id.clone(),
                        label: state.display_name(account),
                        standing: state
                            .choice_standing(account, self.settings.account_usage_display),
                        selected: !state.registry.automatic(provider)
                            && state.registry.is_default(&account.account),
                    })
                    .collect();
                // By the name each is shown under.
                choices.sort_by_cached_key(|choice| name_order(&choice.label));
                (provider, choices)
            })
            .collect()
    }
}
