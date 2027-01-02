//! Accounts: the status bar's account control and the popup it opens, the
//! Accounts pane's table, adding and removing accounts, and the account a
//! new conversation starts on.
//!
//! Figures come from [`crate::account::probe`], which runs each provider's
//! own CLI from an async task and does its file work on the blocking pool;
//! nothing here touches a process or a file on the UI thread. This module
//! only decides when to ask, through [`crate::account::schedule`], and draws
//! whatever came back. Omp's accounts, which Omp picks between itself, are
//! read from the usage record it keeps ([`crate::account::omp`]) on the same
//! pool.
//!
//! # Adding an account
//!
//! An account is added by giving the provider's CLI a home of its own and
//! letting the CLI sign in there, in a terminal the reader can see - the
//! provider's own login, its own browser hand-off, its own device code.
//! cagents never sees what the login produces. When the terminal ends, the
//! home is asked who it is signed in as. A duplicate or unsigned home has
//! its pending registration abandoned while its login and files stay.
//! Other identities join the registry ([`crate::account::registry`]).

use crate::account::login::is_sign_in;
use cagents_ui_settings::DefaultChoice;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ACCOUNT_OWNER: AtomicU64 = AtomicU64::new(1);

use super::*;

use cagents_ui_accounts::forecast::WindowForecast;
#[cfg(test)]
use cagents_ui_accounts::probe::Request;
use cagents_ui_accounts::probe::{
    Admission, Completion, LoginWatch, ProbeOwner, Reply, Usage, reset_since, same_usage_login,
};

use crate::account::login::{login_arguments, sign_in_provider};
use crate::account::routing::{Hold, Reach};
use crate::account::{
    self, Account, AccountHome, AccountId, Identity, LiveReport, UsageSnapshot, UsageStatus,
    UsageWindow,
    cache::{Cache, Catalog, CatalogObservation, Entry},
    home::Homes,
    omp::{self, History},
    probe::{self, Outcome},
    registry::{self, Registered, Registry, Store},
    schedule::{self, Millis, Schedule, Trigger},
};
use crate::agent::{Provider, antigravity};
use crate::interaction::{RichTip, TipRow, TipTone};
use crate::settings::AccountUsageDisplay;

mod actions;
mod address_display;
mod forecast;
mod installs;
pub(super) use installs::InstallEnd;
mod readiness;
pub(super) mod resets;
mod sign_in_return;
pub(super) use sign_in_return::{SignInEnd, sign_in_name, sign_in_service};
mod status_bar;
mod table;
mod views;
use crate::account::name_order::name_order;
use address_display::AddressDisplay;
pub(super) use readiness::Readiness;
#[cfg(test)]
pub(super) use table::tests as table_tests;
#[cfg(test)]
pub(super) use table::{
    forget_cancel_id, forget_confirm_id, forget_item_id, own_settings_cancel_id,
    own_settings_confirm_id, own_settings_item_id,
};

use crate::control::{Refusal, RequestError};

/// Takes the place of a button that signs in while that sign-in is open.
pub(super) const SHOW_SIGN_IN: &str = "Show sign-in";

fn remote_lifecycle<T: serde::de::DeserializeOwned>(
    operation: account::remote::Operation,
) -> Result<T, RequestError> {
    match crate::device_service::request_unless_busy(
        crate::device_service::Operation::AccountLifecycle { operation },
    )? {
        crate::device_service::Reply::AccountLifecycle(value) => {
            serde_json::from_value(value).map_err(|error| RequestError::Failed(error.to_string()))
        }
        _ => Err(RequestError::Failed(
            "The device did not complete its account operation".into(),
        )),
    }
}

pub(super) use table::Sort;

/// An account's `name` on one line, an address with what follows its `@`
/// receding: the part before it is what tells a person's accounts apart.
fn account_name<'a>(name: String) -> crate::ui_controls::FadeText<'a> {
    let domain = name
        .split_once('@')
        .filter(|(user, domain)| !user.is_empty() && !domain.contains(['@', ' ']))
        .map(|(user, _)| user.len()..name.len());
    let text = crate::ui_controls::fade_text(name);
    match domain {
        Some(domain) => text.tint(domain, cosmic::theme::Text::Custom(design::secondary_text)),
        None => text,
    }
}

/// How tall the popover's weekly chart is, axis labels included: compact,
/// beside the window rows it sits under.
const POPOVER_CHART_HEIGHT: f32 = 91.0;

/// Cap concurrent routing requests across this window's conversations.
static ROUTING_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

/// How often a visible, focused window re-reads the clock and asks the
/// schedule whether an account is due. The times the figures are shown with
/// count minutes, so waking for them more often would redraw nothing new.
const TICK: Duration = Duration::from_secs(60);
/// How often a sign-in in progress is checked for its terminal having
/// ended. The check reads only this window's own state; the CLI is asked
/// who it signed in as once, when the terminal ends.
const LOGIN_TICK: Duration = Duration::from_secs(1);
/// How often the clock moves while the start page shows an agent being
/// checked.
const CLOCK_TICK: Duration = Duration::from_secs(1);
/// How long live figures wait before they are written to the cache, so a
/// conversation reporting on every response rewrites the file at most this
/// often.
const LIVE_SAVE_DELAY: Duration = Duration::from_secs(5);
/// How often the daemon is asked about sign-ins no card on screen watches.
/// Each question lists every hosted terminal, so it is asked less often
/// than a card on screen is looked at.
const HOST_CHECK: Millis = 3_000;
/// How long after Omp's usage record was read a tick reads it again. Less
/// than a tick, so a focused window reads it on every one: a local read
/// costs nobody's patience, and Omp records figures as it works.
const OMP_REREAD: Millis = 20_000;
pub(super) const STATUS_BAR_HEIGHT: f32 = 24.0;
const CHIP_HEIGHT: f32 = 20.0;
const CHIP_ICON_SIZE: u16 = 12;
const POPOVER_WIDTH: f32 = 420.0;

/// The width of an account popover's scrolling body.
pub(super) fn account_popover_width() -> f32 {
    crate::ui_controls::scrolling_width(POPOVER_WIDTH)
}

pub(super) struct State {
    address_display: AddressDisplay,
    accounts: Vec<AccountState>,
    installed: BTreeMap<Provider, bool>,
    /// Whether `installed` was judged on this process's own `PATH` before the
    /// shell's was read, so that a CLI only the shell finds reads as absent.
    installed_provisional: bool,
    /// The providers the device's cagents is too old to run, which `installed`
    /// lists as missing.
    unsupported: BTreeSet<Provider>,
    /// Local metadata reads are superseded independently of usage probes.
    discovery_generation: u64,
    /// Whether the read `discovery_generation` counts has yet to answer.
    discovery_running: bool,
    /// Whether that read's last answer was that it couldn't be done.
    discovery_failed: bool,
    /// What that read asked a device for.
    #[cfg(test)]
    device_read: Option<crate::device_service::Operation>,
    /// The installs whose tab is open in this window.
    installs: Vec<installs::Install>,
    /// `durable.cards.revision()` when `sync_installs` last scanned cards for
    /// open provider-install terminals.
    installs_cards_revision: Option<u64>,
    /// Ordinary probes wait for the refocused window to read shared usage.
    focus_discovery_pending: bool,
    /// Explicit refresh intent survives coalesced discovery; the owner still
    /// has to match when the current metadata read completes.
    discovery_manual: BTreeMap<AccountId, u64>,
    registry: Registry,
    /// A successful authoritative result has admitted the registry's policy.
    /// The constructor's default is only a placeholder until then.
    pub(super) registry_ready: bool,
    /// Accounts were added, removed or chosen since the chats were last
    /// checked against them.
    registry_changed: bool,
    store: Option<Store>,
    homes: Option<Homes>,
    remote_system_homes: BTreeMap<Provider, PathBuf>,
    /// What the device a device window works on says its new agents start
    /// with (#7755). `None` before its daemon answers, or from one too old
    /// to say.
    device_new_agents: Option<crate::new_agents::Defaults>,
    remote_cache_keys: BTreeMap<AccountId, String>,
    /// The clock as of the last event that read it. Views format against
    /// this rather than reading the clock themselves, so a frame is a pure
    /// function of the state and a test can state the time.
    now_ms: Millis,
    /// When this window last set out to learn which agents are ready, which
    /// bounds how long one it knows nothing of reads as being checked.
    looking_since: Millis,
    /// The account whose details the status bar's accounts popup shows, or
    /// None while it lists its scope's accounts (or shows the only one) or
    /// is closed.
    popover: Option<AccountId>,
    /// Whether the "Status bar" pinning choices inside account details are
    /// expanded.
    popover_bar_choices: bool,
    pub(super) cache: Option<Cache>,
    logins: Vec<Login>,
    /// A dismissed preparation may still return a newly created pending home.
    cancelled_code_preparations: BTreeSet<BlockedCodeRecovery>,
    /// Set before asynchronous CLI discovery/home creation, not after it.
    browser_preparing: bool,
    /// Existing-account login preparation, fenced by account-home generation.
    preparing_logins: BTreeSet<u64>,
    preparing_browser_login: Option<u64>,
    /// Whether the daemon is being asked which sign-ins have ended.
    asking_host: bool,
    /// Not before this is the daemon asked again.
    next_host_check: Millis,
    table: table::Table,
    /// Accounts awaiting the selected daemon's lifecycle reply.
    removing: BTreeSet<AccountId>,
    /// Accounts whose home was found signed in to another login than the
    /// one it was added with, and the login each was reported signed in to.
    login_changes_reported: BTreeMap<AccountId, Identity>,
    /// Accounts whose home reported another login, waiting for the
    /// registry to be read again before that is reported.
    login_changes_unconfirmed: BTreeSet<AccountId>,
    /// Accounts whose figures a running conversation reported and the cache
    /// has not been given yet.
    live_unsaved: BTreeSet<AccountId>,
    /// The models each provider last listed, which a new conversation offers
    /// before any provider's CLI is started for it.
    catalogs: BTreeMap<Provider, CatalogObservation>,
    /// The models each account's own CLI listed to a probe. Accounts of one
    /// provider can be offered different models and defaults, so `catalogs`
    /// only stands in for an account without a list here.
    account_catalogs: AccountCatalogs,
    /// Bumped whenever `catalogs` or `account_catalogs` changes so shared
    /// snapshots for chat views refresh only on catalog changes.
    catalog_version: u64,
    /// Cached cross-provider model lists keyed by [`Self::catalog_version`].
    shared_catalogs: std::cell::RefCell<(u64, Arc<crate::app::chat_ui::ModelCatalogs>)>,
    /// Accounts whose list is being read again for a draft.
    pub(super) models_reading: BTreeSet<AccountId>,
    /// When the last read of an account's models failed, until one works.
    pub(super) models_failed: BTreeMap<AccountId, Millis>,
    /// Providers whose running conversation listed models the cache has not
    /// been given yet.
    catalogs_unsaved: BTreeSet<Provider>,
    /// Whether a write of [`State::live_unsaved`] and
    /// [`State::catalogs_unsaved`] is already due.
    saving_live: bool,
    omp: OmpRecord,
    /// Providers the settings turn off: their accounts are neither listed
    /// nor checked, and nothing offers them for new work.
    turned_off: BTreeSet<Provider>,
    /// The account cagents would put first for each agent's next chat, by
    /// the latest readings, which the status bar speaks for whether or not
    /// anything shows the forecasts.
    leads: BTreeMap<Provider, AccountId>,
    /// How each account drains and when it runs out, read from the usage
    /// history while an accounts surface is open.
    forecasts: Arc<forecast::Forecasts>,
    /// Whether forecasts are being computed.
    forecasting: bool,
    /// Whether figures changed while they were, so they are computed again
    /// once done.
    forecast_again: bool,
}

/// Omp's usage record, which lists the accounts Omp keeps and is read
/// rather than probed.
#[derive(Debug, Default)]
struct OmpRecord {
    /// Where the record is, `None` where there is nowhere to look.
    database: Option<PathBuf>,
    /// The accounts it last listed, the one Omp recorded most recently
    /// first, which is the one the status bar leads with.
    accounts: Vec<Account>,
    reading: bool,
    /// When the record was last read.
    read_at: Option<Millis>,
    /// Why the last read found nothing it could use, while it could not.
    problem: Option<String>,
}

impl OmpRecord {
    /// Whether `trigger` at `now` should read the record again. The reader
    /// asking always does; otherwise only a focused window reads, and not
    /// again straight after a read.
    fn due(&self, trigger: Trigger, now: Millis, focused: bool) -> bool {
        self.database.is_some()
            && !self.reading
            && (trigger == Trigger::Manual
                || (focused
                    && self
                        .read_at
                        .is_none_or(|read_at| now.saturating_sub(read_at) >= OMP_REREAD)))
    }
}

impl State {
    pub(super) fn link_home_input(&self) -> Option<widget::Id> {
        self.table.link.as_ref().map(|_| table::link_id())
    }

    #[cfg(test)]
    pub(super) fn use_homes(&mut self, homes: Homes) {
        self.homes = Some(homes);
    }

    #[cfg(test)]
    pub(in crate::app) fn probe_owner(&self, id: &AccountId) -> Option<u64> {
        self.account(id).map(|state| state.owner)
    }

    #[cfg(test)]
    pub(super) fn begin_probe_for_test(
        &mut self,
        id: &AccountId,
        trigger: Trigger,
        now: Millis,
    ) -> Request {
        self.account_mut(id)
            .expect("fixture account")
            .start_probe(trigger, now)
    }

    /// Records what discovery found for `provider`'s CLI, with its accounts
    /// present or not to match.
    #[cfg(test)]
    pub(in crate::app) fn set_cli_for_test(&mut self, provider: Provider, installed: bool) {
        self.installed.insert(provider, installed);
        for state in self.accounts.iter_mut() {
            if state.account.provider == provider {
                state.probe.initialize_presence(installed);
            }
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn set_uses_for_test(&mut self, provider: Provider, uses: bool) {
        if uses {
            self.turned_off.remove(&provider);
        } else {
            self.turned_off.insert(provider);
        }
    }

    /// Whether the startup read of the account registry is still running.
    pub(in crate::app) fn reading_registry(&self) -> bool {
        !self.registry_ready && self.discovery_running
    }

    #[cfg(test)]
    pub(in crate::app) fn looking_for_test(&self) -> bool {
        self.discovery_running
    }

    #[cfg(test)]
    pub(in crate::app) fn discovery_generation_for_test(&self) -> u64 {
        self.discovery_generation
    }

    /// Answers the look under way: whether `provider` is installed.
    #[cfg(test)]
    pub(in crate::app) fn found_for_test(&mut self, provider: Provider, found: bool) {
        self.set_cli_for_test(provider, found);
        self.discovery_running = false;
    }

    /// Answers the look under way: it couldn't be done.
    #[cfg(test)]
    pub(in crate::app) fn look_failed_for_test(&mut self) {
        self.discovery_running = false;
        self.discovery_failed = true;
    }

    /// Leaves the open installs to be found, as after a restart.
    #[cfg(test)]
    pub(in crate::app) fn forget_installs_for_test(&mut self) {
        self.installs.clear();
        self.installs_cards_revision = None;
    }

    /// `provider`'s own account as it is while its home doesn't exist.
    #[cfg(test)]
    pub(super) fn never_set_up_for_test(&mut self, provider: Provider) {
        let now = self.now_ms;
        let account = self
            .account_mut(&Account::system(provider).id())
            .expect("the CLI's own account");
        let usage = account.usage_for_test();
        usage.absent_since = Some(now);
        usage.snapshot = None;
        usage.identity = None;
    }

    /// Records that `provider`'s own account answered a check just now, as
    /// signed in to `email` where it names one.
    #[cfg(test)]
    pub(in crate::app) fn set_answer_for_test(
        &mut self,
        provider: Provider,
        status: UsageStatus,
        email: Option<&str>,
    ) {
        let now = self.now_ms;
        let account = self
            .account_mut(&Account::system(provider).id())
            .expect("the CLI's own account");
        let usage = account.usage_for_test();
        usage.absent_since = None;
        usage.snapshot = Some(UsageSnapshot::state(status, "", now));
        usage.identity = email.map(|email| Identity {
            email: Some(email.into()),
            ..Identity::default()
        });
    }

    /// Whether a sign-in to the CLI's own account may have finished elsewhere.
    #[cfg(test)]
    pub(in crate::app) fn awaits_login_for_test(&self, provider: Provider) -> bool {
        let id = Account::system(provider).id();
        self.accounts
            .iter()
            .find(|state| state.probe.account_id() == &id)
            .is_some_and(|state| state.schedule().awaiting_login(now_ms()))
    }

    /// Marks what discovery found as waiting for the shell's `PATH`.
    #[cfg(test)]
    pub(in crate::app) fn set_provisional_for_test(&mut self) {
        self.installed_provisional = true;
    }

    #[cfg(test)]
    pub(super) fn pending_probe_for_test(&self, id: &AccountId) -> Option<Request> {
        self.account(id)?.probe.pending_for_test()
    }

    /// What a reading of `id` that found `status` delivers.
    #[cfg(test)]
    pub(in crate::app) fn reading_for_test(
        &mut self,
        id: &AccountId,
        status: UsageStatus,
    ) -> Action {
        let now = now_ms();
        let read = self.begin_probe_for_test(id, Trigger::Manual, now);
        Action::ProbeFinished(read.answered(
            Outcome::Answered {
                catalog: None,
                identity: None,
                snapshot: Box::new(account::UsageSnapshot::state(status, "fixture", now)),
            },
            false,
        ))
    }

    /// As if the check that waits for account `id` had been made.
    #[cfg(test)]
    pub(in crate::app) fn check_made_for_test(&mut self, id: &AccountId) {
        let state = self.account_mut(id).expect("fixture account");
        state.queued = None;
        state.limit_refresh_identity = None;
    }

    /// Whether a reading of account `id` is under way.
    #[cfg(test)]
    pub(in crate::app) fn is_reading_for_test(&self, id: &AccountId) -> bool {
        self.account(id)
            .is_some_and(|state| state.schedule().in_flight(now_ms()))
    }

    #[cfg(test)]
    pub(super) fn pending_probe_is_forced_for_test(&self, id: &AccountId) -> bool {
        self.pending_probe_for_test(id)
            .is_some_and(|ticket| ticket.force())
    }

    /// A pending explicit sign-in can finish without admitting unknown default
    /// policy for the other accounts. These watches are in-memory intent only.
    fn probe_policy_ready(&self, id: &AccountId, trigger: Trigger, now: Millis) -> bool {
        self.registry_ready
            || trigger == Trigger::Manual
            || self.account(id).is_some_and(|state| {
                state.sign_in_terminal.is_some() || state.schedule().awaiting_login(now)
            })
    }

    fn shown_in_switcher(&self, account: &AccountState) -> bool {
        account.usage().present || account.account.registry_key().is_some()
    }

    pub(super) fn provider_settings_status(&self, provider: Provider) -> Cow<'static, str> {
        match crate::device::selected() {
            Some(device) if self.installed.get(&provider) == Some(&false) => {
                self.missing_on_device(provider, &device.name).into()
            }
            _ => self.provider_status(provider).into(),
        }
    }

    pub(super) fn provider_status(&self, provider: Provider) -> &'static str {
        self.readiness(provider).label()
    }

    /// The state of a real window, sharing figures with every other window
    /// of this installation through the cache in its state directory, and
    /// accounts through the registry in its configuration directory.
    pub(super) fn installation() -> Self {
        if crate::device::is_remote() {
            let mut state = Self::new(None, None, None);
            state.address_display = AddressDisplay::installation();
            // Device preparation captures daemon environment before the UI
            // starts. Seed system paths immediately: the async registry read
            // must not leave startup drafts or terminals using desktop homes.
            state.remote_system_homes = Account::PROVIDERS
                .into_iter()
                .filter_map(|provider| {
                    let environment =
                        crate::model::agent_recovery::fresh_native_environment(provider, true);
                    Account::system(provider)
                        .home_directory(&|name| environment.get(name).cloned())
                        .map(|home| (provider, home))
                })
                .collect();
            state.sync_accounts();
            return state;
        }
        let mut state = Self::new(
            Cache::installation(),
            Store::installation(),
            Homes::installation(),
        );
        state.address_display = AddressDisplay::installation();
        state.omp.database = omp::database(&|name| std::env::var(name).ok());
        state
    }

    fn new(cache: Option<Cache>, store: Option<Store>, homes: Option<Homes>) -> Self {
        let registry = Registry::default();
        let mut state = Self {
            address_display: AddressDisplay::default(),
            accounts: Vec::new(),
            installed: BTreeMap::new(),
            installed_provisional: false,
            unsupported: BTreeSet::new(),
            discovery_generation: 0,
            discovery_running: false,
            discovery_failed: false,
            #[cfg(test)]
            device_read: None,
            installs: Vec::new(),
            installs_cards_revision: None,
            focus_discovery_pending: false,
            discovery_manual: BTreeMap::new(),
            registry,
            registry_ready: false,
            registry_changed: false,
            store,
            homes,
            remote_system_homes: BTreeMap::new(),
            device_new_agents: None,
            remote_cache_keys: BTreeMap::new(),
            now_ms: now_ms(),
            looking_since: now_ms(),
            popover: None,
            popover_bar_choices: false,
            cache,
            logins: Vec::new(),
            cancelled_code_preparations: BTreeSet::new(),
            browser_preparing: false,
            preparing_logins: BTreeSet::new(),
            preparing_browser_login: None,
            asking_host: false,
            next_host_check: 0,
            table: table::Table::default(),
            removing: BTreeSet::new(),
            live_unsaved: BTreeSet::new(),
            login_changes_reported: BTreeMap::new(),
            login_changes_unconfirmed: BTreeSet::new(),
            catalogs: BTreeMap::new(),
            account_catalogs: BTreeMap::new(),
            catalog_version: 1,
            shared_catalogs: std::cell::RefCell::new((0, Arc::default())),
            models_reading: BTreeSet::new(),
            models_failed: BTreeMap::new(),
            catalogs_unsaved: BTreeSet::new(),
            saving_live: false,
            omp: OmpRecord::default(),
            turned_off: BTreeSet::new(),
            leads: BTreeMap::new(),
            forecasts: Arc::default(),
            forecasting: false,
            forecast_again: false,
        };
        state.sync_accounts();
        state
    }

    /// Whether the project that `repository` records chose account `id`.
    pub(super) fn is_project_default(&self, repository: &std::path::Path, id: &AccountId) -> bool {
        self.account(id).is_some_and(|account| {
            self.registry
                .is_project_default(repository, &account.account)
        })
    }

    fn account(&self, id: &AccountId) -> Option<&AccountState> {
        self.accounts.iter().find(|account| &account.id == id)
    }

    fn account_mut(&mut self, id: &AccountId) -> Option<&mut AccountState> {
        self.accounts.iter_mut().find(|account| &account.id == id)
    }

    /// Makes the account list match the registry and Omp's record: accounts
    /// they no longer name go, new ones join, and every account that stays
    /// keeps what is known about it.
    fn sync_accounts(&mut self) {
        let mut wanted = self.registry.all_accounts(self.homes.as_ref());
        for account in &mut wanted {
            if account.is_system()
                && let Some(path) = self.remote_system_homes.get(&account.provider)
            {
                account.home = account::AccountHome::SystemAt { path: path.clone() };
            }
        }
        wanted.extend(self.omp.accounts.iter().cloned());
        let mut previous: BTreeMap<AccountId, AccountState> = std::mem::take(&mut self.accounts)
            .into_iter()
            .map(|state| (state.id.clone(), state))
            .collect();
        self.accounts = wanted
            .into_iter()
            .map(|account| {
                match previous.remove(&account.id()) {
                    Some(state) if state.account == account => state,
                    // A linked home's recorded path can change in another
                    // window or an edited registry. Its old usage and login
                    // observation then belong to the old path.
                    _ => {
                        let mut state = AccountState::new(account);
                        // Whether its CLI is still installed is the probe's to
                        // find out.
                        state.probe.initialize_presence(!state.account.is_system());
                        state
                    }
                }
            })
            .collect();
        if self
            .popover
            .as_ref()
            .is_some_and(|id| self.account(id).is_none())
        {
            self.popover = None;
        }
        self.table
            .forget_missing(|id| self.accounts.iter().any(|state| &state.id == id));
        self.discovery_manual.retain(|id, owner| {
            self.accounts
                .iter()
                .any(|state| &state.id == id && state.owner == *owner)
        });
    }

    fn discovery_owners(&self) -> Vec<(AccountId, u64)> {
        self.accounts
            .iter()
            .filter(|state| !state.account.is_brokered())
            .map(|state| (state.id.clone(), state.owner))
            .collect()
    }

    pub(super) fn set_registry(&mut self, registry: Registry) {
        if !registry::supersedes(&registry, &self.registry) {
            return;
        }
        self.registry_ready = true;
        if self.registry != registry {
            self.registry = registry;
            self.registry_changed = true;
            self.sync_accounts();
        }
    }

    pub(super) fn display_address<'a>(&self, address: &'a str) -> std::borrow::Cow<'a, str> {
        self.address_display.address(address)
    }

    pub(super) fn display_home_path<'a>(&self, path: &'a str) -> std::borrow::Cow<'a, str> {
        self.address_display.path(path)
    }

    #[cfg(test)]
    pub(super) fn alias_addresses_for_test(&mut self) {
        self.address_display = AddressDisplay::Aliased([1; blake3::KEY_LEN]);
    }

    /// What the reader calls `account`: the name they gave it, else the
    /// address it is signed in as, else what kind of account it is. One of
    /// Omp's accounts is named with the service it signs in to, since one
    /// address can have a login with several.
    fn display_name(&self, account: &AccountState) -> String {
        self.name(account, true)
    }

    /// What the reader calls `account` under its provider's own heading or
    /// right beside its provider's icon/name, without repeating the provider.
    fn short_name(&self, account: &AccountState) -> String {
        self.name_in_context(account, true, false)
    }

    /// Like [`Self::short_name`], naming both logins a disputed login's
    /// records name when `both`.
    fn short_name_with_dispute(&self, account: &AccountState, both: bool) -> String {
        self.name_in_context(account, both, false)
    }

    /// What another row's message calls `account`: [`Self::display_name`],
    /// but with the address it is listed as alone where its records name
    /// two logins, which that row's own message explains, and the system
    /// account named as such, since other rows can carry its address too.
    fn referred_name(&self, account: &AccountState) -> String {
        if !account.account.is_system() || self.registry.label(&account.account).is_some() {
            return self.name(account, false);
        }
        let own = format!("{}'s own login", probe::cli_name(account.account.provider));
        match account.email(&self.registry) {
            Some(address) => format!("{own} ({})", self.display_address(address)),
            None => match account.short_services() {
                Some(services) => format!("{own} ({services})"),
                None => own,
            },
        }
    }

    /// What the question of removing an account calls it and those its chats
    /// can go to: its name alone, or its agent's where it has none. The
    /// CLI's own account is told from another of that name by its folder.
    fn plain_name(&self, account: &AccountState) -> String {
        let system = account.account.is_system();
        if system && !account.is_named(&self.registry) {
            return format!("{} account", account.account.provider.label());
        }
        let name = self.name(account, false);
        let shared = system
            && self
                .of(account.account.provider)
                .any(|other| other.id != account.id && self.name(other, false) == name);
        match account.account.resolved_home().filter(|_| shared) {
            Some(home) => format!(
                "{name} ({})",
                self.display_home_path(&home.to_string_lossy())
            ),
            None => name,
        }
    }

    /// [`Self::display_name`], naming both logins a disputed login's
    /// records name when `both`.
    fn name(&self, account: &AccountState, both: bool) -> String {
        self.name_in_context(account, both, true)
    }

    fn name_in_context(
        &self,
        account: &AccountState,
        both: bool,
        include_provider: bool,
    ) -> String {
        if let Some(service) = account.account.brokered_service() {
            let service = omp::service_label(service);
            return match account.email(&self.registry) {
                Some(email) => format!("{service} · {}", self.display_address(email)),
                None => format!("{service} account"),
            };
        }
        if let Some(label) = self.registry.label(&account.account) {
            return self.address_display.text(label).into_owned();
        }
        let linked_hint = self.linked_home_hint(account);
        if let Some(address) = account.email(&self.registry) {
            let email = self.display_address(address);
            // A login whose records disagree is named by both.
            let email = match account
                .usage()
                .identity
                .as_ref()
                .and_then(|identity| identity.disputed_by.as_deref())
                .filter(|_| both)
            {
                Some(other) => format!("{email} or {}", self.display_address(other)),
                None => email.into_owned(),
            };
            // The address names the login. Where the home lives tells it
            // apart only from another of the provider's logins with the
            // same address.
            if let Some(hint) = linked_hint
                && self.of(account.account.provider).any(|other| {
                    other.id != account.id && other.email(&self.registry) == Some(address)
                })
            {
                return format!("{hint} · {email}");
            }
            let sharing = self
                .of(account.account.provider)
                .filter(|other| {
                    self.registry.label(&other.account).is_none()
                        && other
                            .email(&self.registry)
                            .is_some_and(|other| other.trim().eq_ignore_ascii_case(address.trim()))
                })
                .map(|other| &other.account);
            return match crate::account::shared_address_hint(&account.account, sharing) {
                Some(hint) => format!("{hint} · {email}"),
                None => email,
            };
        }
        // Services alone could be any agent's.
        if let Some(services) = account.short_services() {
            return if include_provider {
                format!("{} ({services})", account.name())
            } else {
                services
            };
        }
        if let Some(hint) = linked_hint {
            return if include_provider {
                format!("{} · {hint}", account.name())
            } else {
                hint
            };
        }
        if account.account.is_system() {
            if include_provider {
                // Named for its CLI rather than as a "default", which another
                // account may be.
                format!("{}'s own login", probe::cli_name(account.account.provider))
            } else {
                "Own login".to_owned()
            }
        } else if let Some(number) = self.unnamed_number(account) {
            if include_provider {
                format!("{} account {number}", account.name())
            } else {
                format!("Account {number}")
            }
        } else if include_provider {
            format!("{} account", account.name())
        } else {
            "Account".to_owned()
        }
    }

    fn linked_home_hint(&self, account: &AccountState) -> Option<String> {
        let AccountHome::Linked { path: home, .. } = &account.account.home else {
            return None;
        };
        let Some(basename) = linked_home_basename(home) else {
            return Some("existing".into());
        };
        let mut hint = PathBuf::from(basename);
        if account.account.provider == Provider::Antigravity {
            // Antigravity's login address may not be known, or may be
            // another's too. Where two paths would have the same label,
            // include just enough of each path to tell them apart in the
            // picker and in Settings.
            let same_name = self
                .of(Provider::Antigravity)
                .filter(|other| {
                    other.id != account.id
                        && self.listed(other)
                        && self.registry.label(&other.account).is_none()
                })
                .filter_map(|other| match &other.account.home {
                    AccountHome::Linked { path, .. } => Some(path.as_path()),
                    _ => None,
                })
                .filter(|other| linked_home_basename(other) == Some(basename))
                .collect::<Vec<_>>();
            if !same_name.is_empty() {
                hint = PathBuf::from(home.file_name()?);
                let ambiguous =
                    |suffix: &Path| same_name.iter().any(|other| other.ends_with(suffix));
                for parent in home.ancestors().skip(1).filter_map(Path::file_name) {
                    hint = Path::new(parent).join(hint);
                    if !ambiguous(&hint) {
                        break;
                    }
                }
                if ambiguous(&hint) {
                    hint = home.clone();
                }
            }
        }
        Some(
            self.address_display
                .path(&hint.to_string_lossy())
                .into_owned(),
        )
    }

    /// Which of its provider's accounts that nothing names `account` is, in
    /// the order they were added, when there are several to tell apart.
    /// An older Antigravity can't be asked for the address, so its accounts are
    /// otherwise alike until the reader names them.
    fn unnamed_number(&self, account: &AccountState) -> Option<usize> {
        if account.account.provider != Provider::Antigravity {
            return None;
        }
        let unnamed = |other: &&AccountState| {
            !other.account.is_system()
                && !other.account.is_brokered()
                && !other.account.is_linked()
                && other.email(&self.registry).is_none()
                && self.registry.label(&other.account).is_none()
        };
        let mut others = self.of(account.account.provider).filter(unnamed);
        let position = others.by_ref().position(|other| other.id == account.id)?;
        let several = position > 0 || others.next().is_some();
        several.then_some(position + 1)
    }

    /// What keeps `account` from being used until it is signed in again.
    fn sign_in_lapsed(&self, account: &AccountState) -> Option<SignInLapsed> {
        if account
            .usage()
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.status == UsageStatus::NeedsLogin)
        {
            return Some(SignInLapsed::SignedOut);
        }
        matches!(
            self.login_conflict(account),
            Some(LoginConflict::Changed { .. })
        )
        .then_some(SignInLapsed::OtherLogin)
    }

    /// Why `account` cannot be trusted to be the login it is listed as, if
    /// it cannot: each account is a home of its own holding a login of its
    /// own, and two rows that are one home, or one login, count one
    /// allowance twice and run each other's work.
    fn login_conflict(&self, account: &AccountState) -> Option<LoginConflict> {
        if account.account.is_brokered() {
            return None;
        }
        let current = account.usage().identity.as_ref();
        if let Some(identity) = current
            && let (Some(reported), Some(other)) =
                (identity.email.as_deref(), identity.disputed_by.as_deref())
        {
            return Some(LoginConflict::Disputed {
                reported: self.display_address(reported).into_owned(),
                other: self.display_address(other).into_owned(),
            });
        }
        if let (Some(registered), Some(current)) = (
            account
                .account
                .registry_key()
                .and_then(|key| self.registry.find(key)),
            current,
        ) && registered.conflicts_with(current)
        {
            // The same address in another organization is told apart by it.
            let recorded = registered.identity();
            let same_address = recorded
                .email
                .as_deref()
                .map(str::trim)
                .zip(current.email.as_deref().map(str::trim))
                .is_some_and(|(mine, theirs)| mine.eq_ignore_ascii_case(theirs));
            let name = |identity: &Identity| {
                let email = self.display_address(identity.email.as_deref().unwrap_or_default());
                match identity.organization.as_deref() {
                    Some(organization) if same_address => {
                        format!("{email} ({})", self.address_display.text(organization))
                    }
                    _ => email.into_owned(),
                }
            };
            return Some(LoginConflict::Changed {
                added_as: name(&recorded),
                now: name(current),
            });
        }
        let home = resolved_home(&account.account);
        let others = self
            .of(account.account.provider)
            .filter(|other| other.id != account.id && !other.account.is_brokered());
        for other in others {
            if home.is_some() && resolved_home(&other.account) == home {
                return Some(LoginConflict::SameHome {
                    with: self.referred_name(other),
                });
            }
            let (Some(mine), Some(theirs)) = (current, other.usage().identity.as_ref()) else {
                continue;
            };
            if !mine.claims_same_login(theirs) {
                continue;
            }
            let with = self.referred_name(other);
            if !mine.same_login(theirs) {
                return Some(LoginConflict::Contradicted {
                    with,
                    because: Contradiction::Disputed,
                });
            }
            if let (Some(mine), Some(theirs)) = (&account.usage().snapshot, &other.usage().snapshot)
                && mine.separate_allowance(theirs, (self.now_ms / 1000) as i64)
            {
                return Some(LoginConflict::Contradicted {
                    with,
                    because: Contradiction::SeparateAllowances,
                });
            }
            return Some(LoginConflict::SameLogin { with });
        }
        None
    }

    /// How `account` stands as one to start new chats on: why it can't be
    /// chosen, else its plan and what it has left. `None` where neither its
    /// plan nor its usage is reported.
    fn choice_standing(&self, account: &AccountState, mode: AccountUsageDisplay) -> Option<String> {
        if let Some(conflict) = self.login_conflict(account) {
            let label = conflict.label();
            // The one in use is chosen already.
            let chosen = !self.registry.automatic(account.account.provider)
                && self.registry.is_default(&account.account);
            return Some(if chosen {
                label.to_owned()
            } else {
                format!("{label}, can't be chosen")
            });
        }
        let chip = choice_chip(account, self.now_ms, mode);
        let shorter = shorter_summary(account, self.now_ms, mode).filter(|shorter| shorter.warns);
        let usage = (chip.known || account.shows_limits()).then_some(chip.text);
        let words: Vec<String> = account
            .plan()
            .into_iter()
            .chain(usage)
            .chain(shorter.map(|shorter| shorter.text))
            .collect();
        (!words.is_empty()).then(|| words.join(" · "))
    }

    /// Whether naming account `id` `name` would give it the name another of
    /// its provider's accounts goes by. Keeping the name it has is always
    /// allowed.
    fn name_taken(&self, id: &AccountId, name: &str) -> bool {
        let (Some(account), Some(name)) = (self.account(id), account::clean_label(name)) else {
            return false;
        };
        if self.registry.label(&account.account) == Some(name.as_str()) {
            return false;
        }
        let name = name.to_lowercase();
        self.of(account.account.provider)
            .filter(|other| other.id != account.id)
            .any(|other| {
                self.display_name(other).to_lowercase() == name
                    || [
                        self.registry.label(&other.account),
                        other.email(&self.registry),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|taken| taken.trim().to_lowercase() == name)
            })
    }

    /// Whether `account`'s login is trusted to be the one it is listed as,
    /// which archiving a duplicate of it relies on.
    fn login_trusted(&self, account: &AccountState) -> bool {
        !matches!(
            self.login_conflict(account),
            Some(
                LoginConflict::Changed { .. }
                    | LoginConflict::Disputed { .. }
                    | LoginConflict::Contradicted { .. }
            )
        )
    }

    fn reported_login_label(&self, account: &AccountState) -> String {
        let reported = account
            .usage()
            .identity
            .as_ref()
            .and_then(|identity| identity.email.as_deref())
            .unwrap_or("reported login");
        format!("Use {} for this account", self.display_address(reported))
    }

    fn reported_login_action(&self, account: &AccountState) -> Option<Action> {
        if !matches!(
            self.login_conflict(account),
            Some(LoginConflict::Changed { .. })
        ) {
            return None;
        }
        Some(Action::UseReportedLogin {
            id: account.id.clone(),
            owner: account.owner,
            identity: account.usage().identity.clone()?,
            expected: Box::new(self.registry.find(account.account.registry_key()?)?.clone()),
        })
    }

    /// A current, unchanged login to retain when archiving a duplicate.
    /// System homes are always kept; prefer them over other registered homes.
    fn duplicate_to_keep(&self, account: &AccountState) -> Option<&AccountState> {
        account.account.registry_key()?;
        if !self.login_trusted(account) {
            return None;
        }
        let identity = account.usage().identity.as_ref()?;
        self.of(account.account.provider)
            .filter(|other| {
                other.id != account.id
                    && !other.account.is_brokered()
                    && other
                        .usage()
                        .identity
                        .as_ref()
                        .is_some_and(|known| identity.same_login(known))
                    && self.login_trusted(other)
            })
            .min_by_key(|other| !other.account.is_system())
    }

    /// The archived accounts of the providers in use, in list order.
    fn archived(&self) -> impl Iterator<Item = &AccountState> {
        self.accounts
            .iter()
            .filter(|account| !self.listed(account) && self.uses(account.account.provider))
    }

    /// The listed account that uses the home of the archived `account`, which
    /// restoring would list twice. Another home with the same login can be
    /// restored: each has its own files, and either can then be archived.
    fn restored_twin(&self, account: &AccountState) -> Option<&AccountState> {
        let home = resolved_home(&account.account)?;
        self.of(account.account.provider)
            .filter(|other| other.id != account.id && !other.account.is_brokered())
            .find(|other| resolved_home(&other.account).as_ref() == Some(&home))
    }

    /// The accounts of `provider`, in list order, whether or not the
    /// provider is turned off: a conversation still open on it keeps its
    /// account, its limit handling and its login checks. What is listed or
    /// offered asks [`Self::uses`] as well.
    fn of(&self, provider: Provider) -> impl Iterator<Item = &AccountState> {
        self.accounts
            .iter()
            .filter(move |account| account.account.provider == provider)
            .filter(|account| self.listed(account))
    }

    /// `accounts` in the order every list of them is in: by the name each
    /// goes by under its provider's heading.
    fn by_name<'a>(
        &self,
        accounts: impl IntoIterator<Item = &'a AccountState>,
    ) -> Vec<&'a AccountState> {
        self.by(accounts, Self::short_name)
    }

    /// `accounts` in the order of `name`, for a list that shows another one
    /// than [`Self::by_name`] goes by.
    fn by<'a>(
        &self,
        accounts: impl IntoIterator<Item = &'a AccountState>,
        name: fn(&Self, &AccountState) -> String,
    ) -> Vec<&'a AccountState> {
        let mut accounts: Vec<_> = accounts.into_iter().collect();
        accounts.sort_by_cached_key(|account| name_order(&name(self, account)));
        accounts
    }

    /// Whether another account can take over the chats of `account`.
    fn has_other_account(&self, account: &AccountState) -> bool {
        let now = now_ms();
        self.of(account.account.provider).any(|other| {
            other.id != account.id
                && !other.account.is_brokered()
                && other.usage().present
                && self.login_conflict(other).is_none()
                && !self.signed_out(other, now)
        })
    }

    /// Whether new work of `provider` goes to whichever account has room.
    pub(super) fn chooses_automatically(&self, provider: Provider) -> bool {
        self.registry.automatic(provider)
    }

    pub(super) fn can_add_account(&self) -> bool {
        Account::PROVIDERS
            .into_iter()
            .any(|provider| self.uses(provider))
    }

    /// Whether `provider` is in use, rather than turned off in the settings.
    pub(super) fn uses(&self, provider: Provider) -> bool {
        !self.turned_off.contains(&provider)
    }

    pub(super) fn device_new_agents(&self) -> Option<&crate::new_agents::Defaults> {
        self.device_new_agents.as_ref()
    }

    pub(super) fn set_device_new_agents(&mut self, reported: Option<crate::new_agents::Defaults>) {
        self.device_new_agents = reported;
    }

    /// Whether `provider` can start a new conversation where this window's
    /// run, by its accounts' last readings.
    pub(super) fn standing(&self, provider: Provider) -> crate::new_agents::Standing {
        use crate::new_agents::{Standing, Unavailable, signed_out};
        let status = |account: &AccountState| {
            let usage = account.usage();
            match &usage.snapshot {
                Some(snapshot) => Some(snapshot.status),
                // A home nobody ever created has never been signed in to, as
                // the first screen says of it. A CLI without a sign-in of its
                // own needs none, there or here.
                None => usage
                    .absent_since
                    .filter(|_| login_arguments(provider, false).is_some())
                    .map(|_| UsageStatus::NeedsLogin),
            }
        };
        let signed_out = signed_out(self.of(provider).map(|account| (provider, status(account))))
            .contains(&provider);
        if self.uses(provider) && self.is_unsupported(provider) {
            return Standing::Unavailable(Unavailable::Unsupported);
        }
        if let Some(why) = Unavailable::of(
            self.uses(provider),
            self.cli_missing(provider).then_some(false),
            signed_out,
        ) {
            return Standing::Unavailable(why);
        }
        let proven = self.of(provider).any(|account| match status(account) {
            Some(UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited) => true,
            Some(UsageStatus::Unavailable) => account.usage().identity.is_some(),
            Some(UsageStatus::NeedsLogin) | None => false,
        });
        if proven {
            Standing::Proven
        } else {
            Standing::Unproven
        }
    }

    /// The providers turned off in the settings, in the order the app lists
    /// providers.
    pub(super) fn turned_off(&self) -> impl Iterator<Item = Provider> + '_ {
        Account::REPORTED
            .into_iter()
            .filter(|provider| self.turned_off.contains(provider))
    }

    /// Starts the usage charts at the range last picked, in this window or
    /// another. Each window then keeps its own until it closes.
    pub(super) fn start_chart_range(&mut self, settings: &AppSettings) {
        self.table.range = forecast::ChartRange::from_days(settings.usage_history_days);
    }

    /// Takes the providers `settings` turns off; whether that changed them.
    pub(super) fn set_turned_off(&mut self, settings: &AppSettings) -> bool {
        let turned_off: BTreeSet<Provider> = Provider::ALL
            .into_iter()
            .filter(|provider| !settings.uses_provider(*provider))
            .collect();
        if turned_off == self.turned_off {
            return false;
        }
        self.turned_off = turned_off;
        if self
            .popover
            .as_ref()
            .and_then(|id| self.account(id))
            .is_some_and(|account| !self.uses(account.account.provider))
        {
            self.popover = None;
        }
        self.table.close_popups();
        if self
            .table
            .link
            .as_ref()
            .and_then(|link| link.provider)
            .is_some_and(|provider| !self.uses(provider))
        {
            self.table.link = None;
        }
        true
    }

    /// The account `provider` starts new work on outside a project at
    /// `now`, where there is a choice of accounts to start on. Omp picks
    /// between its accounts itself.
    fn starts_new_work(&self, provider: Provider, now: Millis) -> Option<StartsNewWork> {
        if provider == Provider::Omp
            || self
                .of(provider)
                .filter(|account| table::listed(self, account))
                .take(2)
                .count()
                < 2
        {
            return None;
        }
        let default = self.reader_default(provider);
        Some(StartsNewWork {
            account: self.new_work_account(provider, now).id(),
            default_signed_out: default
                .as_ref()
                .and_then(|default| self.account(default))
                .is_some_and(|default| self.signed_out(default, now)),
            default,
        })
    }

    /// The account the reader set as `provider`'s default, or None where they
    /// leave the choice to cagents.
    fn reader_default(&self, provider: Provider) -> Option<AccountId> {
        (!self.registry.automatic(provider)).then(|| self.chosen_account(provider).id())
    }

    /// Whether cagents picks an account for some of `provider`'s work, by
    /// what each has left: always, or while the reader's default is out.
    fn chooses_account(&self, provider: Provider) -> bool {
        self.registry.automatic(provider) || self.another_account(&self.chosen_account(provider))
    }

    /// Whether work on `current` has another listed account it could go to,
    /// whatever that one has left.
    fn another_account(&self, current: &Account) -> bool {
        self.alternate_accounts(current, None)
            .any(|candidate| table::listed(self, candidate))
    }

    /// Why `account` takes no work as of `now`, or None where it can, or
    /// where nothing read says that it can't.
    fn stopped(&self, account: &AccountState, now: Millis) -> Option<Stopped> {
        let stopped = |words: &'static str| {
            Some(Stopped {
                words,
                out: false,
                back: None,
            })
        };
        if let Some(conflict) = self.login_conflict(account) {
            return stopped(conflict.label());
        }
        if !account.usage().present {
            return stopped("Unavailable");
        }
        let snapshot = account.usage().snapshot.as_ref()?;
        if snapshot.status == UsageStatus::NeedsLogin {
            return stopped("Signed out");
        }
        if snapshot.summary_status(now) != UsageStatus::Limited {
            return None;
        }
        if !account.shows_limits() {
            return stopped("No usage available");
        }
        Some(Stopped {
            words: "Out",
            out: true,
            back: snapshot.back_at(now),
        })
    }

    /// Whether `account` can take no work for want of a sign-in, rather than
    /// of usage. One whose home was never created has none, and no reading
    /// that says so.
    fn signed_out(&self, account: &AccountState, now: Millis) -> bool {
        match account.probe.snapshot() {
            Some(snapshot) => {
                snapshot.status != UsageStatus::Limited
                    && self.routing_blocked(&account.account, now)
            }
            None => account.usage().absent_since.is_some(),
        }
    }

    /// The account `provider` starts new work on outside a project at
    /// `now`: the default, or while it is out, the one automatic switching
    /// moves to.
    fn new_work_account(&self, provider: Provider, now: Millis) -> Account {
        let chosen = self.chosen_account(provider);
        let missing = self
            .account(&chosen.id())
            .is_some_and(|account| self.signed_out(account, now));
        let out = missing || self.routing_blocked(&chosen, now);
        let gives_way = self.registry.automatic(provider)
            && self
                .account(&chosen.id())
                .and_then(|account| account.usage().snapshot.as_ref())
                .is_some_and(account::routing::only_when_chosen);
        if !out && !gives_way {
            return chosen;
        }
        self.available_alternate(&chosen, None, None, now)
            .or_else(|| {
                // With no plan left, new work starts where it may be billed,
                // but tries one that may have room first.
                let billed = if out {
                    let other = self
                        .alternate_accounts(&chosen, None)
                        .find(|other| self.usage_available_for_routing(other, now))
                        .or_else(|| {
                            // A reset brings back a spent login, not a missing one.
                            self.alternate_accounts(&chosen, None)
                                .filter(|_| missing)
                                .find(|other| self.can_be_billed(other))
                        })?;
                    other.account.clone()
                } else {
                    chosen.clone()
                };
                let plan = self.alternate_accounts(&chosen, None).find(|other| {
                    let read = other.usage().snapshot.as_ref();
                    // Nothing can start on one that was never set up.
                    other.usage().present
                        && self.login_conflict(other).is_none()
                        && account::routing::may_have_room(&other.account, read, None, None, now)
                });
                Some(plan.map_or(billed, |plan| plan.account.clone()))
            })
            .unwrap_or(chosen)
    }

    /// Whether `candidate` was set up to run where each use may be billed, and
    /// can do so.
    fn can_be_billed(&self, candidate: &AccountState) -> bool {
        let usage = candidate.usage();
        usage.present
            && self.login_conflict(candidate).is_none()
            && usage.snapshot.as_ref().is_some_and(|snapshot| {
                account::routing::can_be_billed(
                    &self.registry,
                    &candidate.account,
                    snapshot,
                    usage.identity.as_ref(),
                )
            })
    }

    /// The account chosen for `provider`'s new work outside a project,
    /// whether or not it can take any now.
    fn chosen_account(&self, provider: Provider) -> Account {
        let chosen = self.registry.default_account(provider, self.homes.as_ref());
        self.account(&chosen.id())
            .map_or(chosen, |state| state.account.clone())
    }

    /// The account automatic switching moves to from `current` at `now`,
    /// once `current` reports exhaustion. Alternatives need current
    /// successful quota evidence and a nonconflicting identity.
    #[cfg(test)]
    fn automatic_alternate(&self, current: &Account, now: Millis) -> Option<Account> {
        self.routing_blocked(current, now)
            .then(|| self.available_alternate(current, None, None, now))
            .flatten()
    }

    fn routing_blocked(&self, current: &Account, now: Millis) -> bool {
        self.account(&current.id())
            .filter(|source| !source.probe.usage_superseded(now))
            .and_then(|source| source.probe.snapshot())
            .is_some_and(|snapshot| account::routing::needs_alternate_for(current, snapshot, now))
    }

    /// The accounts work on `current` could go to: `only` that one, where its
    /// project has it chosen.
    fn alternate_accounts<'a>(
        &'a self,
        current: &Account,
        only: Option<&'a AccountId>,
    ) -> impl Iterator<Item = &'a AccountState> {
        let source = current.id();
        self.of(current.provider).filter(move |candidate| {
            candidate.id != source
                && only.is_none_or(|only| candidate.id == *only)
                && !candidate.account.is_brokered()
                && self.listed(candidate)
        })
    }

    /// [`Self::alternate_accounts`] for a conversation on `model`, without
    /// those that don't list it where `current` or another of them does. One
    /// that is out can't take the conversation, so its list decides nothing.
    fn alternates_offering<'a>(
        &'a self,
        current: &Account,
        only: Option<&'a AccountId>,
        model: Option<&str>,
        now: Millis,
    ) -> impl Iterator<Item = &'a AccountState> {
        let alternates: Vec<_> = self.alternate_accounts(current, only).collect();
        let passed_over = model.map_or_else(Vec::new, |model| {
            let offers: Vec<_> =
                std::iter::once(self.account_offers(current.provider, &current.id(), model, now))
                    .chain(alternates.iter().map(|alternate| {
                        (!self.routing_blocked(&alternate.account, now))
                            .then(|| {
                                self.account_offers(current.provider, &alternate.id, model, now)
                            })
                            .flatten()
                    }))
                    .collect();
            account::observations::passed_over(&offers)
        });
        alternates
            .into_iter()
            .enumerate()
            .filter(move |(index, _)| !passed_over.get(index + 1).copied().unwrap_or_default())
            .map(|(_, alternate)| alternate)
    }

    /// The account a draft shown on `shown` would start on that doesn't list
    /// `model`, where it would. Where the daemon `routes` the draft, it tries
    /// the reader's default first whatever the draft shows, and leaves that
    /// only once it is out; with no default, it prefers those that list the
    /// model and are known to have usage left.
    pub(super) fn starts_without_model(
        &self,
        shown: &AccountId,
        provider: Provider,
        model: &str,
        routes: bool,
        now: Millis,
    ) -> Option<AccountId> {
        let lacks = |id: &AccountId| self.account_offers(provider, id, model, now) == Some(false);
        let default = routes.then(|| self.reader_default(provider)).flatten();
        let first = default.as_ref().unwrap_or(shown);
        let Some(account) = self
            .account(first)
            .map(|state| &state.account)
            .filter(|_| routes)
        else {
            return lacks(first).then(|| first.clone());
        };
        if self.routing_blocked(account, now) {
            let start = self
                .available_alternate(account, None, Some(model), now)
                .map_or_else(|| first.clone(), |alternate| alternate.id());
            return lacks(&start).then_some(start);
        }
        let leaves = || {
            default.is_none()
                && self.alternate_accounts(account, None).any(|alternate| {
                    self.account_offers(provider, &alternate.id, model, now) == Some(true)
                        && self.takes_routed_work(alternate, now)
                })
        };
        (lacks(first) && !leaves()).then(|| first.clone())
    }

    /// Whether an account with usage available was passed over because its
    /// list leaves out `model`.
    fn passed_over_for_model(&self, current: &Account, model: &str, now: Millis) -> bool {
        self.alternate_accounts(current, None).any(|alternate| {
            self.takes_routed_work(alternate, now)
                && self.account_offers(current.provider, &alternate.id, model, now) == Some(false)
        })
    }

    /// Whether `account`'s own list has `model`, where one recent enough to
    /// tell has been read.
    pub(super) fn account_offers(
        &self,
        provider: Provider,
        account: &AccountId,
        model: &str,
        now: Millis,
    ) -> Option<bool> {
        self.account_catalogs
            .get(&provider)?
            .get(account)?
            .offers(model, now)
    }

    /// What any account of `provider` calls `model`, or its identifier.
    pub(super) fn model_label<'a>(&'a self, provider: Provider, model: &'a str) -> Cow<'a, str> {
        let catalogs = self
            .catalogs
            .get(&provider)
            .into_iter()
            .chain(
                self.account_catalogs
                    .get(&provider)
                    .into_iter()
                    .flat_map(|catalogs| catalogs.values()),
            )
            .map(|catalog| catalog.models.as_slice());
        crate::app::chat_ui::resolve_model_label(provider, model, catalogs)
    }

    /// Which model lists are known, by a number that each change raises.
    pub(super) fn catalog_version(&self) -> u64 {
        self.catalog_version
    }

    /// Cached cross-provider model lists for chat transcripts and agent rows.
    pub(super) fn model_catalogs(&self) -> Arc<crate::app::chat_ui::ModelCatalogs> {
        let mut cached = self.shared_catalogs.borrow_mut();
        if cached.0 == self.catalog_version {
            return Arc::clone(&cached.1);
        }
        let mut by_provider: BTreeMap<Provider, Vec<crate::chat::Model>> = BTreeMap::new();
        for (&provider, catalog) in &self.catalogs {
            by_provider
                .entry(provider)
                .or_default()
                .extend(catalog.models.iter().cloned());
        }
        for (&provider, accounts) in &self.account_catalogs {
            let entry = by_provider.entry(provider).or_default();
            for catalog in accounts.values() {
                entry.extend(catalog.models.iter().cloned());
            }
        }
        let built = Arc::new(crate::app::chat_ui::ModelCatalogs::new(
            self.catalog_version,
            by_provider,
        ));
        *cached = (self.catalog_version, Arc::clone(&built));
        built
    }

    fn usage_available_for_routing(&self, candidate: &AccountState, now: Millis) -> bool {
        candidate.usage().present
            && !candidate.probe.usage_invalidated(now)
            && candidate.usage().failure.is_none()
            && self.login_conflict(candidate).is_none()
            && candidate
                .usage()
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| account::routing::available(snapshot, now))
    }

    /// Whether work goes to `candidate` without the person choosing it.
    fn takes_routed_work(&self, candidate: &AccountState, now: Millis) -> bool {
        self.usage_available_for_routing(candidate, now)
            && !candidate
                .usage()
                .snapshot
                .as_ref()
                .is_some_and(account::routing::only_when_chosen)
    }

    /// The account work on `current` goes to: the one the background service
    /// would start a chat on, by the same ranking and what each account has
    /// left. It also counts the work running on each and how fast each one's
    /// work has drawn on it, which this window doesn't know.
    fn available_alternate(
        &self,
        current: &Account,
        only: Option<&AccountId>,
        model: Option<&str>,
        now: Millis,
    ) -> Option<Account> {
        let candidates: Vec<_> = self
            .alternates_offering(current, only, model, now)
            .filter(|candidate| self.takes_routed_work(candidate, now))
            .collect();
        // Drawing a view asks this too, so one account isn't ranked.
        if let [only] = candidates.as_slice() {
            return Some(only.account.clone());
        }
        let accounts: Vec<_> = candidates
            .iter()
            .map(|candidate| account::routing::CommandAccount {
                id: &candidate.id,
                provider: current.provider,
                label: None,
                enabled: true,
                // Its usage was just read, which takes a sign-in.
                signed_in: true,
                usage: candidate.usage().snapshot.as_ref(),
                antigravity_models: None,
                sessions: &[],
                expected_subagents: 0,
                evidence: None,
            })
            .collect();
        let variant = account::routing::CommandVariant {
            provider: current.provider,
            model,
            effort: None,
        };
        let evaluation = account::routing::route_command(
            &[variant],
            &accounts,
            None,
            account::routing::Proposal { autonomous: false },
            now,
        );
        if let Some(chosen) = evaluation.chosen() {
            return candidates
                .iter()
                .find(|candidate| candidate.id == chosen.account)
                .map(|candidate| candidate.account.clone());
        }
        // The ranking refuses them all where it lacks figures for the model,
        // as always for Antigravity, whose quotas belong to models. The one
        // with the most left is tried then.
        candidates
            .into_iter()
            .max_by(|left, right| {
                let allowance = |candidate: &AccountState| {
                    candidate
                        .usage()
                        .snapshot
                        .as_ref()
                        .and_then(UsageSnapshot::binding_window)
                        .map_or(1.0, UsageWindow::left)
                };
                allowance(left)
                    .total_cmp(&allowance(right))
                    .then_with(|| right.id.cmp(&left.id))
            })
            .map(|candidate| candidate.account.clone())
    }

    /// Whether `account` is listed, rather than archived.
    fn listed(&self, account: &AccountState) -> bool {
        !account
            .account
            .registry_key()
            .is_some_and(|key| self.registry.is_archived(key))
    }

    /// Whether any account of `provider` other than `except` has a probe in
    /// flight, which the next one waits for: several CLIs of one provider
    /// starting at once would only compete for the same machine.
    fn provider_busy(&self, provider: Provider, except: &AccountId, now: Millis) -> bool {
        self.of(provider)
            .any(|account| &account.id != except && account.schedule().in_flight(now))
    }

    /// The discovery owns CLI presence even when a row has cached usage.
    fn apply_discovered_presence(
        &mut self,
        restored: &[Restored],
        installed: &BTreeMap<Provider, bool>,
        from_device: bool,
    ) {
        for restored in restored {
            let Some(state) = self
                .accounts
                .iter_mut()
                .find(|state| state.id == restored.id)
            else {
                continue;
            };
            let provider = state.account.provider;
            let retain_presence = from_device && self.installed.get(&provider) == Some(&true);
            if !state.probe.discover(
                restored.present,
                installed.get(&provider).copied(),
                retain_presence,
            ) {
                continue;
            }
            if !restored.present && self.popover.as_ref() == Some(&restored.id) {
                self.popover = None;
            }
        }
    }

    /// Takes what a load found for each account: whether it has a CLI to ask,
    /// and what the cache had for it.
    fn restore(&mut self, restored: Vec<Restored>) {
        let now = now_ms();
        for restored in restored {
            let Some(state) = self.account_mut(&restored.id) else {
                continue;
            };
            let initialized = state.probe.restore(restored.present, restored.entry, now);
            if restored.present
                && matches!(state.queued, Some(Trigger::Focus | Trigger::Tick))
                && state.probe.has_fresh_cached_usage(now)
            {
                state.queued = None;
            }
            if initialized && !restored.present && self.popover.as_ref() == Some(&restored.id) {
                self.popover = None;
            }
        }
    }

    /// Takes what a read of Omp's usage record found at `now`. A record
    /// that is gone takes its accounts with it; one that could not be read
    /// leaves them as they were, saying why they are not newer.
    fn take_history(&mut self, history: History, now: Millis) {
        self.omp.reading = false;
        self.omp.read_at = Some(now);
        self.omp.problem = None;
        let brokered = match history {
            History::Missing => Vec::new(),
            History::Unreadable(message) => {
                self.omp.problem = Some(message.clone());
                for state in &mut self.accounts {
                    if state.account.is_brokered() {
                        state.probe.brokered_failure(message.clone(), now);
                    }
                }
                return;
            }
            History::Read(brokered) => brokered,
        };
        self.omp.accounts = brokered
            .iter()
            .map(|brokered| brokered.account.clone())
            .collect();
        self.sync_accounts();
        for brokered in brokered {
            let Some(state) = self.account_mut(&brokered.account.id()) else {
                continue;
            };
            state
                .probe
                .brokered_answer(brokered.identity, brokered.snapshot);
        }
    }

    /// The models `provider` last listed, in a conversation or to a probe.
    pub(super) fn catalog(&self, provider: Provider) -> Option<&Catalog> {
        self.catalog_observation(provider)
            .map(|entry| &entry.catalog)
    }

    pub(super) fn catalog_observation(&self, provider: Provider) -> Option<&CatalogObservation> {
        self.catalogs.get(&provider)
    }

    /// The models a conversation of `provider` on `account` can choose from:
    /// what that account's CLI listed, or the provider's latest list while
    /// the account, or its list, is unknown.
    pub(super) fn catalog_for(
        &self,
        provider: Provider,
        account: Option<&AccountId>,
    ) -> Option<&CatalogObservation> {
        CatalogObservation::for_account(
            account.and_then(|account| self.account_catalogs.get(&provider)?.get(account)),
            self.catalog_observation(provider),
        )
    }

    /// Whether the last discovery found no CLI for `provider` where this
    /// window's conversations run: on its device, for a device window.
    /// Unknown until discovery answers on the shell's `PATH`, which is not
    /// absence.
    pub(super) fn cli_missing(&self, provider: Provider) -> bool {
        !self.installed_provisional && self.cli_installed(provider) == Some(false)
    }

    /// Whether the device's cagents is too old to run `provider`, so that
    /// installing its CLI there wouldn't help.
    pub(super) fn is_unsupported(&self, provider: Provider) -> bool {
        self.unsupported.contains(&provider)
    }

    /// Why `provider` can't run on `device`, where [`Self::cli_missing`].
    fn missing_on_device(&self, provider: Provider, device: &str) -> String {
        if self.is_unsupported(provider) {
            format!("{} needs a newer cagents on {device}", provider.label())
        } else {
            format!("{} isn’t installed on {device}", probe::cli_name(provider))
        }
    }

    /// Whether the last discovery found a CLI for `provider`, if it has
    /// answered.
    pub(super) fn cli_installed(&self, provider: Provider) -> Option<bool> {
        self.installed.get(&provider).copied()
    }

    /// Whether a new conversation can be started on `provider`: its CLI is
    /// not known to be missing, and it has listed its models before or one
    /// of its accounts has a CLI to run.
    pub(super) fn offers(&self, provider: Provider) -> bool {
        self.uses(provider)
            && !self.cli_missing(provider)
            && (self
                .catalog(provider)
                .is_some_and(|catalog| !catalog.models.is_empty())
                || self.of(provider).any(|account| account.usage().present))
    }

    /// Takes what the provider listed using the same rules as the shared cache.
    fn take_catalog(
        &mut self,
        provider: Provider,
        catalog: impl Into<CatalogObservation>,
        now: Millis,
    ) -> bool {
        let catalog = catalog.into();
        let learned = CatalogObservation::learn_reasoning(
            self.account_catalogs
                .get_mut(&provider)
                .into_iter()
                .flat_map(BTreeMap::values_mut),
            provider,
            &catalog,
            now,
        );
        let changed =
            CatalogObservation::record(&mut self.catalogs, provider, catalog, now) || learned;
        if changed {
            self.catalog_version = self.catalog_version.saturating_add(1);
        }
        changed
    }

    /// Takes the list a probe of `account` read, for that account and as its
    /// provider's latest.
    pub(super) fn take_account_catalog(
        &mut self,
        account: &AccountId,
        provider: Provider,
        catalog: CatalogObservation,
        now: Millis,
    ) -> bool {
        let listed = CatalogObservation::record_account(
            self.account_catalogs.entry(provider).or_default(),
            account.clone(),
            provider,
            self.catalogs.get(&provider),
            catalog.clone(),
            now,
        );
        let took = self.take_catalog(provider, catalog, now);
        if listed && !took {
            self.catalog_version = self.catalog_version.saturating_add(1);
        }
        took || listed
    }

    /// Why Omp's usage record could not be read, when it could not.
    pub(super) fn omp_problem(&self) -> Option<&str> {
        self.omp.problem.as_deref()
    }

    /// What the accounts running conversations reported on since the last
    /// write leave for the cache.
    fn take_live_entries(&mut self) -> Vec<(Account, Entry)> {
        std::mem::take(&mut self.live_unsaved)
            .iter()
            .filter_map(|id| {
                let state = self.account(id)?;
                Some((
                    state.account.clone(),
                    Entry {
                        identity: state.usage().recorded_identity(),
                        snapshot: state.usage().snapshot.clone()?,
                        inventory_observed_at: state.probe.inventory_observed_at(),
                    },
                ))
            })
            .collect()
    }

    /// What running conversations listed since the last write leave for the
    /// cache.
    fn take_live_catalogs(&mut self) -> Vec<(Provider, CatalogObservation)> {
        std::mem::take(&mut self.catalogs_unsaved)
            .into_iter()
            .filter_map(|provider| Some((provider, self.catalogs.get(&provider)?.clone())))
            .collect()
    }

    /// The identities of the system accounts, as last reported, for telling
    /// a new login apart from them.
    fn system_identities(&self) -> Vec<(Provider, Identity)> {
        self.accounts
            .iter()
            .filter(|account| account.account.is_system())
            .filter_map(|account| {
                Some((account.account.provider, account.usage().identity.clone()?))
            })
            .collect()
    }
}

/// A window with no cache and no registry: nothing it learns outlives it or
/// reaches another window, which is what a test fixture wants.
impl Default for State {
    fn default() -> Self {
        Self::new(None, None, None)
    }
}

/// Applied again against the latest durable registry by the save task.
fn adopt_reported_login(registry: &mut Registry, expected: &Registered, identity: &Identity) {
    if registry.find(expected.key) == Some(expected) {
        registry.adopt_identity(expected.key, identity);
    }
}

/// Why an account row does not stand for a login of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LoginConflict {
    /// Its home now reports another login than the one it was added with:
    /// something replaced the credentials in it.
    Changed { added_as: String, now: String },
    /// It is the same home as another row.
    SameHome { with: String },
    /// Its home is signed in to the same login as another row's.
    SameLogin { with: String },
    /// Two records of its credentials name different logins: `reported`,
    /// the one its CLI reads, and `other`.
    Disputed { reported: String, other: String },
    /// It reports the same login as another row, `with`, which other
    /// evidence contradicts.
    Contradicted {
        with: String,
        because: Contradiction,
    },
}

/// Why a listed account can't be used until it is signed in again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignInLapsed {
    SignedOut,
    /// Its home is signed in to another login than the one it was added with.
    OtherLogin,
}

/// What contradicts two rows reporting one login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Contradiction {
    /// One of them is disputed: its records name two logins.
    Disputed,
    /// Their weekly allowances reset at different times.
    SeparateAllowances,
}

impl LoginConflict {
    fn label(&self) -> &'static str {
        match self {
            Self::Changed { .. } => "Login changed",
            Self::SameHome { .. } => "Same home",
            Self::SameLogin { .. } => "Same login",
            Self::Disputed { .. } | Self::Contradicted { .. } => "Identity conflict",
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Changed { added_as, now } => format!(
                "Added as {added_as}, but its home is now signed in to {now}. Sign it in to {added_as} again, or remove it."
            ),
            Self::SameHome { with } => {
                format!("This is the same home as {with}, so both rows are one login.")
            }
            Self::SameLogin { with } => format!(
                "Signed in to the same login as {with}. Both share one usage limit. Use Archive duplicate in the extra home's menu to keep its files, or sign it in to another login."
            ),
            Self::Disputed { reported, other } => format!(
                "Claude Code has two records of who this login is: one names {reported}, the other {other}. Only one is right, so these figures may be {other}'s. Sign in again to settle which login this is."
            ),
            Self::Contradicted {
                with,
                because: Contradiction::Disputed,
            } => format!(
                "Reports the same login as {with}, whose records disagree about who it is, so neither is known to be a duplicate. Sign in again on {with} to settle it."
            ),
            Self::Contradicted {
                with,
                because: Contradiction::SeparateAllowances,
            } => format!(
                "Reports the same login as {with}, but their weekly limits reset at different times, so they are separate logins and at least one of them is named wrongly. Sign in again to settle which login this is."
            ),
        }
    }
}

/// The status bar's accounts icon, which opens the popup on every account.
pub(super) const BAR_CONTROL_ID: &str = "account.bar";

/// Which accounts the status bar's accounts popup is about, which is also the
/// control in the bar it opens beside: the accounts icon, an agent's preview,
/// or the account named as running low after the previews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupScope {
    /// Every account of every agent turned on.
    All,
    /// One agent's accounts.
    Provider(Provider),
    /// The accounts in use running low that no preview speaks for.
    RunningLow,
}

impl PopupScope {
    /// The bar control that opens the popup on these accounts, where Escape
    /// returns the keyboard.
    pub(super) fn opener(self) -> widget::Id {
        match self {
            Self::All => widget::Id::new(BAR_CONTROL_ID),
            Self::Provider(provider) => {
                widget::Id::new(format!("{BAR_CONTROL_ID}.{}", provider.executable()))
            }
            Self::RunningLow => widget::Id::new(format!("{BAR_CONTROL_ID}.low")),
        }
    }
}

struct AccountState {
    /// Replacements get a new owner even when a home changes back to its old path.
    owner: u64,
    account: Account,
    id: AccountId,
    probe: ProbeOwner,
    /// A probe that came due while another account of the same provider was
    /// being probed, and starts once that one answers.
    queued: Option<Trigger>,
    /// The login whose newly rejected request needs fresh inventory.
    limit_refresh_identity: Option<Option<Identity>>,
    limit_wake: Option<(u64, Millis)>,
    next_limit_wake: u64,
    /// This window's explicit re-login intent lasts through its terminal,
    /// including browser handoffs that outlive the usual polling grace.
    sign_in_terminal: Option<TerminalId>,
    /// Whether that sign-in ended without a reading since that found the
    /// account signed in.
    sign_in_unread: bool,
    /// The reading of the account a sign-in that worked is waiting for.
    reading_sign_in: Option<SignInReading>,
    confirmed: LoginConfirmed,
    reset: resets::State,
}

/// The reading that says what a sign-in that worked signed in as.
#[derive(Debug, Clone, Copy)]
struct SignInReading {
    /// When the sign-in worked.
    since: Millis,
    /// Whether the account was asked again after not answering.
    retried: bool,
    /// Whether the account didn't answer, so nothing is on its way.
    unanswered: bool,
}

impl SignInReading {
    /// A reading that takes longer has no answer to wait for.
    const WAIT_MS: Millis = 30_000;

    fn new(since: Millis) -> Self {
        Self {
            since,
            retried: false,
            unanswered: false,
        }
    }

    /// Whether an answer is still expected.
    fn awaited(self, now: Millis) -> bool {
        !self.unanswered && now.saturating_sub(self.since) < Self::WAIT_MS
    }
}

/// How often this window has read an account as signed in, for conversations
/// to tell a reading made since their sign-in failed from an older one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::app) struct LoginConfirmed {
    /// Readings that found it signed in.
    pub(in crate::app) readings: u64,
    /// Those that followed a sign-in, or a reading that found it signed out.
    pub(in crate::app) sign_ins: u64,
}

enum QueuedProbes {
    Provider(Provider),
    Forced(Option<Provider>),
}

impl AccountState {
    fn queued_forced_check(&self) -> Option<Trigger> {
        self.queued
            .filter(|trigger| matches!(trigger, Trigger::Manual | Trigger::Limit))
    }

    fn begin_sign_in(&mut self, now: Millis) {
        // A result from before this login cannot confirm the new login intent.
        // Abandon that scheduling slot so a fresh verification can start.
        self.owner = NEXT_ACCOUNT_OWNER.fetch_add(1, Ordering::Relaxed);
        self.reset.begin_sign_in();
        self.limit_refresh_identity = None;
        self.limit_wake = None;
        self.queued = None;
        self.reading_sign_in = None;
        self.probe.begin_sign_in(now);
    }

    fn new(account: Account) -> Self {
        Self {
            owner: NEXT_ACCOUNT_OWNER.fetch_add(1, Ordering::Relaxed),
            id: account.id(),
            probe: ProbeOwner::new(account.clone()),
            account,
            queued: None,
            limit_refresh_identity: None,
            limit_wake: None,
            next_limit_wake: 0,
            sign_in_terminal: None,
            sign_in_unread: false,
            reading_sign_in: None,
            confirmed: LoginConfirmed::default(),
            reset: resets::State::default(),
        }
    }

    #[cfg(test)]
    fn start_probe(&mut self, trigger: Trigger, now: Millis) -> Request {
        self.probe.start_for_test(trigger, now)
    }

    fn usage(&self) -> &Usage {
        self.probe.usage()
    }

    /// Whether it reports how much is left; see [`account::shows_usage_limits`].
    fn shows_limits(&self) -> bool {
        account::shows_usage_limits(self.account.provider, &self.usage().snapshot)
    }

    /// Takes up a reading that said nothing of the sign-in that just worked:
    /// the account is asked once more, soon, as what kept it from answering
    /// has often passed by then. After that, its next reading is due as any
    /// other's is.
    fn sign_in_not_read(&mut self) -> Option<Task<Message>> {
        /// Long enough for another window's reading to be done with the CLI.
        const AGAIN: Duration = Duration::from_secs(3);
        let reading = self.reading_sign_in.as_mut()?;
        if reading.retried {
            reading.unanswered = true;
            return None;
        }
        reading.retried = true;
        let (id, owner) = (self.id.clone(), self.owner);
        Some(cosmic::task::future(async move {
            tokio::time::sleep(AGAIN).await;
            Message::AccountUi(Action::ReadSignInAgain { id, owner })
        }))
    }

    /// Lets go of the sign-in this window started, whose end the next reading
    /// answers for.
    fn end_sign_in(&mut self) {
        self.sign_in_unread |= self.sign_in_terminal.take().is_some();
    }

    fn login_confirmed(&self) -> bool {
        let usage = self.usage();
        usage.snapshot.as_ref().is_some_and(|snapshot| {
            crate::account::probe::confirms_login(usage.identity.as_ref(), snapshot.status)
        })
    }

    fn schedule(&self) -> &Schedule {
        self.probe.schedule()
    }

    #[cfg(test)]
    fn usage_for_test(&mut self) -> &mut Usage {
        self.probe.usage_for_test()
    }

    #[cfg(test)]
    fn schedule_for_test(&mut self) -> &mut Schedule {
        self.probe.schedule_for_test()
    }

    fn name(&self) -> &'static str {
        self.account.provider.label()
    }

    fn plan(&self) -> Option<String> {
        if self.probe.profile_pending() {
            return None;
        }
        let snapshot = self.usage().snapshot.as_ref();
        account::plan_display(
            self.account.provider,
            snapshot
                .and_then(|snapshot| snapshot.plan.as_deref())
                .or_else(|| self.usage().identity.as_ref()?.plan.as_deref()),
            snapshot.and_then(|snapshot| snapshot.plan_display_name.as_deref()),
            snapshot.and_then(|snapshot| snapshot.rate_limit_tier.as_deref()),
        )
    }

    fn plan_tooltip(&self) -> Option<RichTip<'static>> {
        let tier = self
            .usage()
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.rate_limit_tier.as_deref())
            .filter(|tier| !tier.trim().is_empty());
        Some(
            RichTip::new(format!("Plan: {}", self.plan()?))
                .rows(tier.map(|tier| TipRow::new("Reported rate-limit tier", tier.to_owned()))),
        )
    }

    /// The login this account is known as: the one it was added with, and
    /// otherwise whatever its CLI last reported. A home that now reports
    /// another login keeps its name; [`State::login_conflict`] says so.
    fn email<'a>(&'a self, registry: &'a Registry) -> Option<&'a str> {
        self.account
            .registry_key()
            .and_then(|key| registry.find(key)?.email.as_deref())
            .or_else(|| {
                let usage = self.usage();
                usage
                    .identity
                    .as_ref()
                    .and_then(|identity| identity.email.as_deref())
                    .or_else(|| usage.sign_in_name.as_ref()?.address())
            })
    }

    /// Whether anything of the account's own names it: the reader's label,
    /// its address, or the services it signs in to.
    fn is_named(&self, registry: &Registry) -> bool {
        registry.label(&self.account).is_some()
            || self.email(registry).is_some()
            || self.short_services().is_some()
    }

    /// The services the account signs in to, where its provider runs on
    /// others' logins and knows no address, as short as a name has to be.
    fn short_services(&self) -> Option<String> {
        self.usage().sign_in_name.as_ref()?.short_services()
    }

    /// Every service the account signs in to, where `name` leaves some out.
    fn services_beyond(&self, name: &str) -> Option<String> {
        let services = self.usage().sign_in_name.as_ref()?.services().join(", ");
        (!services.is_empty() && !name.contains(&services)).then_some(services)
    }

    /// The window every summary of this account leads with as of `now`,
    /// while its figures are figures rather than a state: see
    /// [`UsageSnapshot::lead_window`].
    fn headline(&self, now: Millis) -> Option<&UsageWindow> {
        let snapshot = self.usage().snapshot.as_ref()?;
        matches!(
            snapshot.status,
            UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
        )
        .then(|| snapshot.lead_window(now))
        .flatten()
    }

    /// Whether, as of `now`, every window of this account's figures has
    /// reset since they were read, which leaves no window to lead with.
    fn refilled(&self, now: Millis) -> bool {
        self.usage().snapshot.as_ref().is_some_and(|snapshot| {
            matches!(
                snapshot.status,
                UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
            ) && snapshot.summary_status(now) != UsageStatus::Limited
                && snapshot.refilled(now)
        })
    }

    /// How `window`'s figure reads, by consumed allowance, whatever the
    /// display mode. Old figures and failed checks are no current warning.
    fn usage_tone(&self, window: &UsageWindow, now: Millis) -> ChipTone {
        match &self.usage().snapshot {
            Some(snapshot)
                if self.usage().failure.is_none()
                    && !window_is_stale(snapshot, window, now)
                    && matches!(
                        snapshot.status,
                        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
                    ) =>
            {
                // A spent window that explains Limited belongs to that window
                // alone (whose own `used >= 1.0` already maps to Exhausted), so
                // a week with plenty left never turns red because the session
                // is used up.
                //
                // A provider warning is about one window: the one it marked (if
                // not a special allowance), else the one the account leads
                // with. Every other window speaks for itself by its own figure,
                // and a warning another current window over the line already
                // explains belongs to that window, not the lead.
                let status = snapshot.summary_status(now);
                let status = if status == UsageStatus::Limited {
                    if !snapshot.summary(now).limited_beyond
                        || account::is_special_allowance(window)
                    {
                        UsageStatus::Ok
                    } else {
                        UsageStatus::Limited
                    }
                } else if status == UsageStatus::Warning {
                    let warned = snapshot
                        .windows
                        .iter()
                        .find(|warned| warned.binding && !account::is_special_allowance(warned))
                        .or_else(|| snapshot.lead_window(now));
                    let explained_elsewhere = !warned.is_some_and(|warned| warned.binding)
                        && snapshot.windows.iter().any(|other| {
                            other != window
                                && other.used > design::BUDGET_WARNING
                                && !snapshot.window_has_reset(other, now)
                        });
                    if account::is_special_allowance(window)
                        || warned.is_none_or(|warned| warned != window)
                        || explained_elsewhere
                    {
                        UsageStatus::Ok
                    } else {
                        UsageStatus::Warning
                    }
                } else {
                    status
                };
                ChipTone::of_usage(status, window.used)
            }
            _ => ChipTone::Stale,
        }
    }
}

/// A sign-in running in a terminal, for an account that is not yet in the
/// registry. Its terminal is found by the home it signs in to, which survives
/// the terminal being relaunched or restored under another id.
#[derive(Debug, Clone)]
struct Login {
    provider: Provider,
    key: uuid::Uuid,
    home: PathBuf,
    phase: LoginPhase,
    /// How many times the home has been asked who it is signed in as.
    attempts: u32,
    /// The terminal whose end the home was last asked about, if it ran. A
    /// tab that runs another since was started over.
    asked_of: Option<TerminalId>,
    /// Not before this is the home asked again.
    next_check: Millis,
    /// When the sign-in began, as the registry's pending entry records it.
    started_at: Millis,
    /// Picked up from an earlier run, with no terminal in this window. Its
    /// pending registration is settled only once no other window is likely
    /// still signing in; its home and history remain on disk.
    recovered: bool,
    /// The daemon was too busy to admit the last question, which did
    /// nothing; asking it again spends no attempt.
    after_busy: bool,
    /// The account a save found this sign-in already listed as, whose
    /// pending entry is still to be abandoned once the daemon admits it.
    duplicate_of: Option<AccountId>,
    /// The warning that the daemon refused the request now waiting before
    /// doing anything was posted. Its retries do not post it again, so a
    /// dismissal stands.
    refusal_noticed: bool,
    /// How many times abandoning the pending entry failed for a reason other
    /// than such a refusal; it is sent again until [`LOGIN_ATTEMPTS`].
    discard_failures: u32,
    /// A cancelled preparation produced this pending entry without opening a
    /// terminal. Keep its cleanup available if the automatic retries run out.
    discard_cancelled_code: bool,
}

/// How many times a sign-in's home is asked who it is signed in as before
/// the person is asked whether to try again.
const LOGIN_ATTEMPTS: u32 = 3;
/// How long after a failed question the home is asked again, per attempt.
const LOGIN_RETRY: Millis = 5_000;
/// How long after the daemon refused a sign-in's request before doing
/// anything - it was busy, or the account list was held - it is asked again.
/// The refusal did nothing and is not a failure, so this neither grows nor
/// counts against [`LOGIN_ATTEMPTS`].
const LOGIN_REFUSED_RETRY: Millis = 2_000;
/// How old a pending sign-in with no terminal in this window must be before
/// this window asks its home who it is signed in as.
const RECOVER_AFTER: Millis = 60 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginPhase {
    /// The terminal is running the provider's login.
    Waiting,
    /// The terminal ended and the home is being asked who it signed in as.
    Verifying,
    /// The answer is in; the home is being registered.
    Settling,
    /// The terminal ended with nothing signed in, and its tab still offers to
    /// try again. The pending entry stays for that until the tab closes:
    /// without it, a second try that works would have nothing to save.
    Unfinished,
    /// The home could not say who signed in; it is asked again on request.
    Unconfirmed,
    /// The home is signed in, but saving the account failed; it is tried
    /// again on request.
    SaveFailed,
    /// Nothing signed in; the home's pending entry is being abandoned.
    Discarding,
    /// The home is signed in, and the daemon refused to save it before doing
    /// anything; the same save is sent again from `next_check`, without
    /// asking the home.
    SaveWaiting,
    /// Nothing signed in, and the daemon refused to abandon the pending entry
    /// before doing anything, or abandoning it failed; it is sent again from
    /// `next_check`.
    DiscardWaiting,
    /// The callback could not be acquired; retain the row until dismissed.
    CallbackBlocked,
    /// The blocked row reserved a local device-code preparation.
    PreparingCode(uuid::Uuid),
    /// The blocked row handed off to a code sign-in; it can still be dismissed.
    CodeStarted,
    /// A cancelled preparation's pending entry still needs to be abandoned.
    DiscardFailed,
}

impl Login {
    /// Whether a browser sign-in still has its page to finish, rather than an
    /// answer being checked.
    fn can_use_code(&self) -> bool {
        self.provider == Provider::Codex
            && (self.phase == LoginPhase::Unfinished
                || (self.phase == LoginPhase::Waiting && self.attempts == 0))
    }
}

impl LoginPhase {
    fn can_dismiss_blocked(self) -> bool {
        matches!(
            self,
            Self::CallbackBlocked | Self::PreparingCode(_) | Self::CodeStarted
        )
    }
}

impl Login {
    fn new(provider: Provider, key: uuid::Uuid, home: PathBuf) -> Self {
        Self {
            provider,
            key,
            home,
            phase: LoginPhase::Waiting,
            attempts: 0,
            asked_of: None,
            next_check: 0,
            started_at: now_ms(),
            recovered: false,
            after_busy: false,
            duplicate_of: None,
            refusal_noticed: false,
            discard_failures: 0,
            discard_cancelled_code: false,
        }
    }

    /// Follows the sign-in from the start again, with every attempt ahead.
    fn wait_again(&mut self) {
        self.phase = LoginPhase::Waiting;
        self.attempts = 0;
        self.next_check = 0;
        self.after_busy = false;
        self.refusal_noticed = false;
    }

    fn account(&self) -> Account {
        Account::managed(self.provider, self.key, self.home.clone())
    }
}

pub use crate::account::remote::Settled;

/// The models each account's own CLI listed.
type AccountCatalogs = BTreeMap<Provider, BTreeMap<AccountId, CatalogObservation>>;

/// The lists the cache keeps by account key, by the account each belongs to.
fn account_catalogs<'a>(
    cached: &BTreeMap<String, CatalogObservation>,
    accounts: impl IntoIterator<Item = (Provider, AccountId, Option<&'a str>)>,
) -> AccountCatalogs {
    let mut catalogs = AccountCatalogs::new();
    for (provider, id, key) in accounts {
        // Accounts that share a home share its list.
        if let Some(catalog) = key.and_then(|key| cached.get(key)) {
            catalogs
                .entry(provider)
                .or_default()
                .insert(id, catalog.clone());
        }
    }
    catalogs
}

/// What the startup load found.
#[derive(Debug, Clone)]
pub struct Loaded {
    generation: u64,
    registry: Result<Registry, String>,
    restored: Vec<Restored>,
    catalogs: BTreeMap<Provider, CatalogObservation>,
    account_catalogs: AccountCatalogs,
    installed: BTreeMap<Provider, bool>,
    /// Whether presence was judged on the interface's own `PATH` because the
    /// shell had not yet said what a terminal would search.
    provisional: bool,
}

/// What the startup load found for one account.
#[derive(Debug, Clone)]
pub struct Restored {
    id: AccountId,
    present: bool,
    entry: Option<Entry>,
}

#[derive(Debug, Clone, Copy)]
pub enum RegistrySaveOrigin {
    Requested,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BlockedCodeRecovery {
    login: uuid::Uuid,
    request: uuid::Uuid,
}

#[derive(Debug, Clone)]
pub enum Action {
    RemoteHomeReady(
        Provider,
        Result<crate::account::remote::Created, RequestError>,
    ),
    RemoteLoaded(
        u64,
        Result<Box<crate::device_service::AccountSnapshot>, String>,
    ),
    RemoteLogin(AccountId, u64, Result<LaunchRecipe, String>),
    /// A sign-in's terminal ended with its login finished.
    SignInWorked(CardId),
    /// Reads the account again after a sign-in to it worked and it didn't
    /// answer.
    ReadSignInAgain {
        id: AccountId,
        owner: u64,
    },
    /// Closes a finished sign-in's terminal for where it was started from.
    LeaveSignIn(CardId),
    /// The conversation a sign-in led back to shows what sends its message
    /// again, or `None` where something else holds the keyboard.
    SendAgainShown(Option<CardId>),
    /// Installs a provider's CLI, in a terminal that shows it.
    Install(Provider),
    /// The CLI that `CardId`'s terminal installed was found.
    Installed(CardId),
    Tick,
    /// Moves the clock while an agent on the start page is being checked, so
    /// a check that takes too long stops reading as one.
    Clock,
    /// Forecasts were computed from the usage history.
    Forecasted(Arc<forecast::Forecasts>),
    Loaded(Box<Loaded>),
    /// Presence judged again on the shell's `PATH`, once it is known.
    Located {
        generation: u64,
        owners: Vec<(AccountId, u64)>,
        restored: Vec<Restored>,
        installed: BTreeMap<Provider, bool>,
    },
    ProbeFinished(Reply),
    /// The models a draft's account can choose from were looked up.
    ModelsRead(AccountId, Provider, Option<CatalogObservation>),
    /// Omp's usage record was read.
    OmpRead(History),
    /// Checks an account again now, whatever its figures' age: a failed
    /// check's Try again, or a read a reset or sign-in made due. Routine
    /// freshness is the schedule's, never the reader's job.
    Refresh(AccountId),
    ResetStart(AccountId, String, String, bool),
    ResetConfirm(AccountId),
    ResetRecover(AccountId, String),
    ResetCancel(AccountId),
    ResetFinished {
        id: AccountId,
        owner: u64,
        key: String,
        result: Result<Box<account::resets::ConsumeOutcome>, String>,
    },
    /// The debounce on an explicit check lifted, so a failed check's Try
    /// again can offer another.
    ManualReady,
    LimitReady {
        id: AccountId,
        owner: u64,
        generation: u64,
    },
    /// Live figures are due to be written to the cache.
    SaveLive,
    /// Shows an account's details in the status bar's accounts popup,
    /// opening it if it is closed. `None`, or the account already shown,
    /// closes it.
    Popover(Option<AccountId>),
    /// Lists the accounts of a scope in the status bar's accounts popup,
    /// opening it beside that scope's control if it is not open there.
    AccountList(PopupScope),
    /// Escape closed the open popover or menu: focus goes back to `opener`.
    Dismiss(widget::Id),
    /// Escape on the open popover's or menu's own surface: it withdraws the
    /// question the popover asks, else dismisses it back to `opener`.
    Escape(widget::Id),
    /// Include a stable usage row in this provider's status-bar preview.
    PreviewRow {
        id: AccountId,
        key: String,
        included: bool,
    },
    /// Show or hide the status-bar pinning checkboxes inside account details.
    ToggleBarChoices,
    OpenPane,
    OpenAddMenu,
    SignIn(AccountId),
    UseReportedLogin {
        id: AccountId,
        owner: u64,
        identity: Identity,
        expected: Box<Registered>,
    },
    SignInWithCode(AccountId),
    /// The CLI and browser callback were checked off the interface thread.
    LoginReady {
        owner: u64,
        id: AccountId,
        provider: Provider,
        device: bool,
        program: Result<(PathBuf, Option<std::ffi::OsString>), String>,
    },
    /// The registry was read again, as another window may have changed it.
    RegistryLoaded(Result<Box<Registry>, String>),
    /// A change this window made to the registry was written, or was not.
    Saved {
        origin: RegistrySaveOrigin,
        result: Result<Box<Registry>, RequestError>,
    },
    /// Starts adding an account; `device` asks Codex for a device code
    /// rather than a browser hand-off.
    Add {
        provider: Provider,
        device: bool,
    },
    UseCodeForBlockedLogin(uuid::Uuid),
    /// Cancels a new Codex account's browser sign-in and starts one with a
    /// code.
    UseCodeInstead(uuid::Uuid),
    LinkStart,
    /// Opens the Accounts link form with the home of a saved conversation.
    RelinkAntigravityHome(String),
    LinkInput(String),
    /// Asks for the folder in the desktop's picker.
    LinkBrowse,
    LinkBrowsed(Result<Option<PathBuf>, String>),
    /// The folders an agent has run in that no account uses.
    LinkFolders(Vec<(Provider, PathBuf)>),
    /// Adds one of those.
    LinkFound(Provider, PathBuf),
    /// Whose the folder at a path is, by its files.
    LinkTold {
        path: String,
        result: Result<Option<Provider>, String>,
    },
    /// The reader's answer to whose it is.
    LinkAgent(Provider),
    LinkCommit,
    LinkCancel,
    LinkReady {
        key: uuid::Uuid,
        result: Result<Box<Registry>, RequestError>,
    },
    /// The new account's home and CLI are ready, or could not be.
    HomeReady {
        provider: Provider,
        device: bool,
        recovery: Option<BlockedCodeRecovery>,
        /// The settings its copy was made without, by name.
        left_out: Vec<String>,
        /// It was to sign in through the browser, which turned out to be
        /// taken.
        code_instead: bool,
        result: Result<(uuid::Uuid, PathBuf, PathBuf, Option<std::ffi::OsString>), String>,
    },
    /// The settings, by name, that the account of a sign-in taken up from an
    /// earlier run was made without.
    LoginLeftOut {
        key: uuid::Uuid,
        left_out: Vec<String>,
    },
    LoginTick,
    /// Asks once more who a sign-in signed in, and saves the account.
    CheckLogin(uuid::Uuid),
    LoginCallbackBlocked(uuid::Uuid),
    /// A busy daemon refused to say who a sign-in's home is signed in as;
    /// nothing was asked of the home.
    LoginRefusedBusy(uuid::Uuid),
    /// The daemon refused, before doing anything, to abandon the pending
    /// entry of a sign-in found to be `existing`, an account already listed.
    LoginDuplicateRefused {
        key: uuid::Uuid,
        existing: AccountId,
        refusal: Refusal,
    },
    /// The daemon's answer for sign-ins whose terminals this window is not
    /// watching: the ones whose terminals have ended.
    LoginsEnded(Result<Vec<(uuid::Uuid, TerminalId)>, String>),
    /// A sign-in card off the strip on screen had its terminal closed
    /// through the daemon, or could not.
    OffstripClosed {
        card: CardId,
        requested: bool,
        source: Box<TerminalSession>,
        result: Result<(), String>,
    },
    LoginVerified {
        key: uuid::Uuid,
        outcome: Box<Outcome>,
    },
    LoginSettled {
        key: uuid::Uuid,
        result: Result<Box<Settled>, RequestError>,
    },
    CancelLogin(uuid::Uuid),
    SetDefault(AccountId),
    SetAutomatic(Provider),
    SetProjectDefault(crate::model::ProjectId, AccountId),
    ClearProjectDefault(crate::model::ProjectId, Provider),
    Rename(AccountId),
    RenameInput(String),
    RenameCommit,
    RenameCancel,
    /// Asks to remove an account; [`Action::RemoveConfirm`] does it.
    Remove(AccountId),
    RemoveConfirm(AccountId),
    RemoveCancel,
    /// Goes to a pane that keeps the account from being removed.
    RemovalPane(CardId),
    /// A managed account was signed out and archived, or why it wasn't.
    Archived {
        id: AccountId,
        result: Result<account::remote::Archived, RequestError>,
    },
    ArchiveDuplicate(AccountId),
    /// Shows or hides the archived accounts.
    ShowArchived(bool),
    /// Lists an archived account again.
    Unarchive(AccountId),
    /// A removal finished: the registry as it now stands and what was left
    /// behind, or why it was not removed.
    Removed {
        id: AccountId,
        result: Result<Box<(Registry, Option<String>)>, RequestError>,
    },
    /// Opens a row's menu, or closes it with `None`.
    Menu(Option<AccountId>),
    AddMenu(bool),
    /// Whether the Codex account whose menu is open has settings of its own.
    OwnSettingsRead {
        id: AccountId,
        result: Result<Option<account::home::OwnSettings>, String>,
    },
    /// Gives an account settings of its own, or the shared ones again.
    OwnSettings(AccountId, bool),
    /// Goes back to the shared ones though its own differ.
    OwnSettingsDiscard(AccountId),
    OwnSettingsCancel,
    OwnSettingsChanged {
        id: AccountId,
        own: bool,
        result: Result<Option<account::home::OwnSettings>, String>,
    },
    Sort(Sort),
    /// Folds a provider's accounts away under its heading, or unfolds them.
    Collapse(Provider),
    /// Shows or hides a provider's usage history above its accounts.
    History(Provider),
    /// Opens a provider heading's menu, or closes it with `None`.
    ProviderMenu(Option<Provider>),
    /// How far back and ahead the pooled charts reach.
    ChartRange(forecast::ChartRange),
}

impl Action {
    /// Whether the action is one the status bar's accounts popup sends, which
    /// goes on while it holds the keyboard as the chrome popup open.
    pub(super) fn sent_by_popover(&self) -> bool {
        matches!(
            self,
            Self::Popover(_)
                | Self::Escape(_)
                | Self::Dismiss(_)
                | Self::AccountList(_)
                | Self::SetDefault(_)
                | Self::SetAutomatic(_)
                | Self::OpenPane
                | Self::Refresh(_)
                | Self::Install(_)
                | Self::SignIn(_)
                | Self::SignInWithCode(_)
                | Self::CancelLogin(_)
                | Self::CheckLogin(_)
                | Self::UseReportedLogin { .. }
                | Self::ResetStart(..)
                | Self::ResetConfirm(_)
                | Self::ResetCancel(_)
                | Self::ResetRecover(..)
                | Self::PreviewRow { .. }
                | Self::ToggleBarChoices
        )
    }

    /// Whether this is the reader acting on the account surfaces, which a
    /// dialog in front of them must stop. Closing a popup never is.
    pub(super) fn blocked_while_modal(&self) -> bool {
        matches!(
            self,
            Self::ResetStart(_, _, _, _)
                | Self::ResetConfirm(_)
                | Self::ResetRecover(_, _)
                | Self::Refresh(_)
                | Self::Install(_)
                | Self::Popover(Some(_))
                | Self::AccountList(_)
                | Self::OpenPane
                | Self::OpenAddMenu
                | Self::UseReportedLogin { .. }
                | Self::SignIn(_)
                | Self::SignInWithCode(_)
                | Self::Add { .. }
                | Self::UseCodeForBlockedLogin(_)
                | Self::UseCodeInstead(_)
                | Self::LinkStart
                | Self::LinkBrowse
                | Self::LinkFound(..)
                | Self::LinkAgent(_)
                | Self::RelinkAntigravityHome(_)
                | Self::LinkCommit
                | Self::CancelLogin(_)
                | Self::CheckLogin(_)
                | Self::SetDefault(_)
                | Self::SetAutomatic(_)
                | Self::SetProjectDefault(_, _)
                | Self::ClearProjectDefault(_, _)
                | Self::Rename(_)
                | Self::RenameCommit
                | Self::Remove(_)
                | Self::RemoveConfirm(_)
                | Self::RemovalPane(_)
                | Self::ArchiveDuplicate(_)
                | Self::ShowArchived(_)
                | Self::Unarchive(_)
                | Self::Menu(Some(_))
                | Self::AddMenu(true)
                | Self::OwnSettings(..)
                | Self::OwnSettingsDiscard(_)
                | Self::Sort(_)
                | Self::Collapse(_)
                | Self::History(_)
                | Self::ProviderMenu(Some(_))
                | Self::ChartRange(_)
        )
    }
}

fn now_ms() -> Millis {
    crate::chat::now_ms().unwrap_or_default()
}

/// Writes figures and models running conversations reported to the cache
/// other windows read. Blocking: finding an account's cache key resolves its
/// home.
fn store_live(
    cache: &Cache,
    entries: Vec<(Account, Entry)>,
    catalogs: Vec<(Provider, CatalogObservation)>,
) {
    for (account, entry) in entries {
        if let Err(error) = cache.store_account(&account, entry) {
            tracing::debug!(%error, "live account usage could not be cached");
        }
    }
    for (provider, catalog) in catalogs {
        if let Err(error) = cache.store_catalog(provider, catalog) {
            tracing::debug!(%error, ?provider, "listed models could not be cached");
        }
    }
}

fn restore(
    accounts: &[Account],
    cache: Option<&Cache>,
    now: Millis,
    installed: &BTreeMap<Provider, bool>,
    provisional: bool,
) -> Vec<Restored> {
    let mut entries = cache.map(|cache| cache.load(now)).unwrap_or_default();
    accounts
        .iter()
        .filter_map(|account| {
            let installed = installed.get(&account.provider).copied();
            let home = account.resolved_home();
            let present = if account.is_system() {
                let installed = installed.filter(|found| *found || !provisional);
                system_discovery_presence(home.as_deref(), installed)?
            } else {
                home.is_some_and(|home| home.is_dir()) && installed == Some(true)
            };
            Some(Restored {
                id: account.id(),
                present,
                entry: account.cache_key().and_then(|key| entries.remove(&key)),
            })
        })
        .collect()
}

/// A path the window could not inspect has not been found missing.
fn system_discovery_presence(home: Option<&Path>, installed: Option<bool>) -> Option<bool> {
    if installed == Some(false) {
        return Some(false);
    }
    match std::fs::metadata(home?) {
        Ok(metadata) if metadata.is_dir() => installed,
        Ok(_) => Some(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

fn is_stale(snapshot: &UsageSnapshot, now: Millis) -> bool {
    usage_is_old(snapshot, now) || reset_since(snapshot, now)
}

fn usage_is_old(snapshot: &UsageSnapshot, now: Millis) -> bool {
    now.saturating_sub(snapshot.observed_at) > schedule::DISPLAY_STALE_AFTER
}

fn window_is_stale(snapshot: &UsageSnapshot, window: &UsageWindow, now: Millis) -> bool {
    now.saturating_sub(snapshot.window_observed_at(window)) > schedule::DISPLAY_STALE_AFTER
        || snapshot.window_has_reset(window, now)
}

/// When the oldest figure of `snapshot` is from, once one is too old to
/// pass for current. Reports renew its windows one by one, so its own age
/// counts only when it has none.
fn old_since(snapshot: &UsageSnapshot, now: Millis) -> Option<Millis> {
    if snapshot.windows.is_empty() {
        return usage_is_old(snapshot, now).then_some(snapshot.observed_at);
    }
    snapshot
        .windows
        .iter()
        .filter(|window| window_is_stale(snapshot, window, now))
        .map(|window| snapshot.window_observed_at(window))
        .min()
}

/// When the figure of `window` is from, once it is too old to pass for
/// current: `updated 40 minutes ago`.
fn updated(snapshot: &UsageSnapshot, window: &UsageWindow, now: Millis) -> Option<String> {
    window_is_stale(snapshot, window, now)
        .then(|| crate::ui_controls::recorded_ms(snapshot.window_observed_at(window)))
        .flatten()
        .map(|observed| {
            format!(
                "updated {}",
                crate::ui_controls::Calendar::at_unix_ms(now)
                    .recent(observed)
                    .in_sentence()
            )
        })
}

/// One account usage figure: its label and gauge always describe the same
/// whole percentage, regardless of which display mode the reader chose.
#[derive(Debug, Clone, PartialEq)]
struct UsageFigure {
    text: String,
    fraction: f32,
}

fn usage_figure(used: f32, mode: AccountUsageDisplay) -> UsageFigure {
    // Providers can report over-cap consumption; only the remaining amount
    // is capped. Gauge geometry already saturates at full for fractions
    // above one.
    let (percent, suffix) = match mode {
        AccountUsageDisplay::Left => (account::percent_left(used), "left"),
        AccountUsageDisplay::Used => (account::percent_used(used), "used"),
    };
    UsageFigure {
        text: format!("{percent}% {suffix}"),
        fraction: percent as f32 / 100.0,
    }
}

fn unix_seconds(now: Millis) -> i64 {
    i64::try_from(now / 1_000).unwrap_or(i64::MAX)
}

/// When a window resets, as the popover states it.
fn reset_line(window: &UsageWindow, now: Millis) -> Option<String> {
    let resets_at = window.resets_at?;
    let now_seconds = unix_seconds(now);
    let moment = account::format_local_moment(resets_at, now_seconds);
    Some(if resets_at <= now_seconds {
        format!("Reset at {moment}; refresh for current figures")
    } else {
        format!(
            "Resets in {} · {moment}",
            account::format_remaining(resets_at - now_seconds)
        )
    })
}

/// How long until a window resets, as a table cell states it.
fn reset_countdown(window: &UsageWindow, now: Millis) -> Option<String> {
    let resets_at = window.resets_at?;
    let now_seconds = unix_seconds(now);
    Some(if resets_at <= now_seconds {
        "reset".into()
    } else {
        account::format_remaining(resets_at - now_seconds)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChipTone {
    Current,
    /// Current figures running low: worth a glance before starting work.
    Low,
    /// Current figures at or next to the limit: new work will fail or stall.
    Exhausted,
    /// Figures the reader should not plan around: old, or from before a
    /// reset.
    Stale,
    /// Something the reader has to do.
    Attention,
}

impl ChipTone {
    /// How current figures read, from the provider's own verdict and from
    /// how full the window the chip leads with is.
    fn of_usage(status: UsageStatus, used: f32) -> Self {
        if status == UsageStatus::Limited || used > design::BUDGET_CRITICAL {
            Self::Exhausted
        } else if status == UsageStatus::Warning || used > design::BUDGET_WARNING {
            Self::Low
        } else {
            Self::Current
        }
    }

    /// The tone of the chip's ring: the accent every gauge shares however
    /// little is left, which the fill says, and muted when stale, so an
    /// out-of-date figure never reads as a live one.
    pub(super) fn ring_tone(self) -> Option<design::Tone> {
        (self == Self::Stale).then_some(design::Tone::Themed(design::muted_color))
    }

    /// The figure beside the chip's gauge: ordinary ink, or a caption's own
    /// muted ink when stale. What an account has left is no alarm, so its
    /// words say it is low or out and its color doesn't.
    pub(super) fn text_class(self) -> cosmic::theme::Text {
        match self {
            Self::Current | Self::Low | Self::Attention | Self::Exhausted => {
                cosmic::theme::Text::Default
            }
            Self::Stale => cosmic::theme::Text::Custom(design::muted_text),
        }
    }

    /// Whether the account can't, or soon can't, take work.
    pub(super) fn warns(self) -> bool {
        matches!(self, Self::Low | Self::Exhausted | Self::Attention)
    }

    /// The tone of a detailed bar, as [`Self::ring_tone`] has it.
    fn bar_tone(self) -> design::Tone {
        self.ring_tone()
            .unwrap_or(design::Tone::Themed(design::accent_color))
    }
}

/// Why an account takes no work, in the words of its row.
struct Stopped {
    words: &'static str,
    /// Whether for want of usage, which leaves its ring empty.
    out: bool,
    /// When it does again, where that is known.
    back: Option<Millis>,
}

/// What an account's chip says.
#[derive(Debug, Clone, PartialEq)]
struct Chip {
    /// What is left, or the state that stands in for it.
    text: String,
    /// When that resets, or how old it is.
    when: Option<String>,
    /// The displayed usage fraction of the binding window, drawn as the ring.
    usage_fraction: Option<f32>,
    tone: ChipTone,
    /// Whether it says anything of the account's allowance. Without, as while
    /// a check runs or where the provider reports nothing, the status bar
    /// shows the account's name alone.
    known: bool,
    /// The account's name and its figures, or one sentence when it has none.
    tooltip: RichTip<'static>,
}

impl Chip {
    /// The figure and when it resets, as one line.
    fn words(&self) -> Cow<'_, str> {
        match &self.when {
            Some(when) => format!("{} · {when}", self.text).into(),
            None => self.text.as_str().into(),
        }
    }
}

/// What an account that is out of usage says wherever it is named: until
/// when, where that is known.
///
/// `for_model` dates when `shown` (a specific model or pool chosen for the bar
/// or running in a chat) is back rather than when the whole account is.
fn out_of_usage(
    snapshot: &UsageSnapshot,
    shown: Option<&UsageWindow>,
    for_model: bool,
    now: Millis,
) -> String {
    let back = match shown {
        Some(window) if for_model && window.kind == account::WindowKind::Scoped => {
            snapshot.model_back_at(window, now)
        }
        _ => snapshot.back_at(now),
    };
    match back {
        Some(at) => format!(
            "Out of usage until {}",
            account::format_local_moment(unix_seconds(at), unix_seconds(now))
        ),
        None => "Out of usage".to_owned(),
    }
}

/// Whether `shown`, the window an account's summary leads with, leaves the
/// account nothing as of `now`.
fn is_out(snapshot: &UsageSnapshot, shown: Option<&UsageWindow>, now: Millis) -> bool {
    snapshot.limited_beyond(shown, now)
        || (snapshot.summary_status(now) == UsageStatus::Limited
            && shown.is_some_and(|window| window.used >= 1.0))
}

/// The shorter limit on the same models as an account's leading window (such
/// as Claude's session or Antigravity's 5-hour window), shown beside the week
/// without a ring.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ShorterSummary {
    /// Matching [`preview_window_key`], so a user-chosen status-bar row for
    /// this same window does not repeat its warning.
    pub preview_key: String,
    /// e.g. `"5-hour: 80% left"`, `"5-hour: 6% left · 55m"`, or
    /// `"5-hour: out until 11:56"`.
    pub text: String,
    /// `Stale` when calm or stale, `Low` past `BUDGET_CRITICAL`, and
    /// `Exhausted` when used up.
    pub tone: ChipTone,
    /// Current and next to its end (`> BUDGET_CRITICAL`) or used up.
    pub warns: bool,
}

fn shorter_summary(
    account: &AccountState,
    now: Millis,
    mode: AccountUsageDisplay,
) -> Option<ShorterSummary> {
    let snapshot = account.usage().snapshot.as_ref()?;
    shorter_summary_from(account, snapshot, snapshot.summary(now), now, mode)
}

fn shorter_summary_from(
    account: &AccountState,
    snapshot: &UsageSnapshot,
    summary: account::UsageSummary<'_>,
    now: Millis,
    mode: AccountUsageDisplay,
) -> Option<ShorterSummary> {
    let (shorter, state) = summary.shorter?;
    let stale = account.usage().failure.is_some() || window_is_stale(snapshot, shorter, now);
    let name = account::window_name(shorter);
    let now_seconds = unix_seconds(now);
    let mut countdown = None;
    let (mut text, tone, warns) = match state {
        account::ShorterState::Out if !stale => {
            let text = match shorter.resets_at.filter(|at| *at > now_seconds) {
                Some(at) => format!(
                    "{name}: out until {}",
                    account::format_local_moment(at, now_seconds)
                ),
                None => format!("{name}: out"),
            };
            (text, ChipTone::Exhausted, true)
        }
        account::ShorterState::Critical if !stale => {
            let figure = usage_figure(shorter.used, mode);
            countdown = reset_countdown(shorter, now)
                .filter(|_| shorter.resets_at.is_some_and(|at| at > now_seconds));
            (format!("{name}: {}", figure.text), ChipTone::Low, true)
        }
        _ => (
            format!("{name}: {}", usage_figure(shorter.used, mode).text),
            ChipTone::Stale,
            false,
        ),
    };
    if let Some(countdown) = countdown {
        text.push_str(" · ");
        text.push_str(&countdown);
    }
    Some(ShorterSummary {
        preview_key: preview_window_key(account.account.provider, shorter),
        text,
        tone,
        warns,
    })
}

/// What stands in the place of figures an account's provider didn't give,
/// after "Limits" or "Usage", and why there are none.
fn unreported_limits(account: &AccountState) -> (&'static str, String) {
    let provider = account.account.provider;
    if account::reports_usage_limits(provider) {
        let usage = account.usage();
        let detail = usage
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.detail.as_deref())
            .filter(|detail| !detail.is_empty());
        let text = if detail == Some(account::MUSE_LIMITS_NOT_REPORTED_YET) {
            "not reported yet"
        } else {
            "unavailable"
        };
        let why = detail.map_or_else(
            || format!("{} hasn't said how much is used.", provider.label()),
            str::to_owned,
        );
        (text, why)
    } else {
        let why = format!(
            "{} has usage limits but doesn't report them, so cagents can't show how much is left.",
            provider.label()
        );
        ("not reported", why)
    }
}

/// Why a working account of a provider that always reports limits has none
/// to show, as a sentence for the reader: its last check confirmed the
/// sign-in, plan and models, but could not read what is left.
fn unread_limits(provider: Provider, snapshot: &UsageSnapshot) -> Option<String> {
    if !account::limits_expected(provider)
        || !snapshot.windows.is_empty()
        || !matches!(
            snapshot.status,
            UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
        )
    {
        return None;
    }
    let name = provider.label();
    Some(match snapshot.detail.as_deref().map(str::trim) {
        // Saved before cagents read Antigravity's quota, by a check that
        // did not ask for it.
        Some(detail) if detail == format!("{name} does not report usage limits") => {
            format!("{name}'s usage limits haven't been checked yet.")
        }
        Some(detail) if !detail.is_empty() => {
            let mut detail = detail.to_owned();
            if !detail.ends_with(['.', '!', '?']) {
                detail.push('.');
            }
            detail
        }
        _ => format!("{name} didn't return any usage limits for this account."),
    })
}

/// Why no usage of `account` can be drawn, in a tooltip of its own.
fn unread_usage(account: &AccountState, now: Millis) -> String {
    let provider = account.account.provider;
    let name = provider.label();
    let usage = account.usage();
    let Some(snapshot) = &usage.snapshot else {
        return match &usage.failure {
            Some(failure) => format!("Couldn't check its usage: {failure}"),
            None => "Its usage hasn't been checked yet".into(),
        };
    };
    let said = || snapshot.detail.clone().filter(|detail| !detail.is_empty());
    match snapshot.status {
        UsageStatus::NeedsLogin => "Sign in to see its usage".into(),
        UsageStatus::Unavailable => said().unwrap_or_else(|| format!("{name} reports no usage")),
        _ if snapshot.limited_beyond(snapshot.summary(now).lead, now) => {
            said().unwrap_or_else(|| format!("{name} reports usage is limited"))
        }
        _ => unread_limits(provider, snapshot).unwrap_or_else(|| {
            if account.shows_limits() {
                format!("{name} reports no usage limits for this account")
            } else {
                unreported_limits(account).1
            }
        }),
    }
}

/// The status-bar row `window` is saved as: `window:` and its key, under the
/// name that outlasts the provider's renames of it.
fn preview_window_key(provider: Provider, window: &UsageWindow) -> String {
    let key = match provider {
        Provider::Claude => account::claude::stable_window_key(&window.key),
        Provider::Codex
        | Provider::Omp
        | Provider::Antigravity
        | Provider::Muse
        | Provider::OpenCode
        | Provider::Vibe => &window.key,
    };
    format!("window:{key}")
}

/// Whether the reader chose the row `key` for the status bar.
fn preview_row_included(selected: Option<&Vec<String>>, key: &str) -> bool {
    selected.is_some_and(|rows| rows.iter().any(|row| row == key))
}

/// The status-bar row shown when the reader has not saved a selection for
/// `provider`: the account's main leading limit (its week).
fn default_preview_row(
    provider: Provider,
    snapshot: &UsageSnapshot,
    now: Millis,
) -> Option<String> {
    snapshot
        .lead_window(now)
        .or_else(|| snapshot.ordered_windows().into_iter().next())
        .map(|window| preview_window_key(provider, window))
}

/// What the reader knows a saved status-bar row as, for one the account no
/// longer reports and so has no label for.
fn preview_row_name(row: &str) -> String {
    if row == "credits" {
        return "Extra usage".into();
    }
    let key = row.strip_prefix("window:").unwrap_or(row);
    // Antigravity keys a window by its model pool and its own bucket id.
    if let Some((pool, bucket)) = key
        .strip_prefix("agy:")
        .and_then(|rest| rest.rsplit_once(':'))
    {
        let period = if bucket.ends_with("5h") {
            "5-hour".into()
        } else if bucket.ends_with("weekly") {
            "Weekly".into()
        } else {
            account::humanize(bucket)
        };
        return format!("{pool} · {period}");
    }
    match key.split_once(':') {
        _ if key == "session" => "5-hour".into(),
        _ if key == "weekly_all" => "Weekly".into(),
        Some(("weekly_scoped", scope)) => format!("Weekly · {scope}"),
        _ => account::humanize(key),
    }
}

fn preview_chips(
    account: &AccountState,
    name: &str,
    now: Millis,
    selected: Option<&Vec<String>>,
    mode: AccountUsageDisplay,
) -> Vec<Chip> {
    let Some(selected) = selected else {
        return vec![chip(account, name, now, mode)];
    };
    let Some(snapshot) = &account.usage().snapshot else {
        return vec![chip(account, name, now, mode)];
    };
    if !matches!(
        snapshot.status,
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
    ) || unread_limits(account.account.provider, snapshot).is_some()
    {
        // Nothing was read, so no saved row can be shown or called missing:
        // the chip says why there are no figures.
        return vec![chip(account, name, now, mode)];
    }
    let provider = account.account.provider;
    let windows: Vec<_> = snapshot
        .ordered_windows()
        .into_iter()
        .filter(|window| selected.contains(&preview_window_key(provider, window)))
        .collect();
    let multiple = windows.len() > 1 || selected.iter().any(|key| key == "credits");
    let mut chips: Vec<_> = windows
        .into_iter()
        .map(|window| {
            let refilled = snapshot.window_has_reset(window, now);
            let mut summary = chip_with_window(
                account,
                name,
                now,
                |snapshot| {
                    snapshot
                        .windows
                        .iter()
                        .find(|candidate| candidate.key == window.key)
                },
                true,
                mode,
            );
            if summary.usage_fraction.is_some() {
                if refilled {
                    summary = refilled_chip(account, name, mode);
                } else if multiple {
                    summary.when = None;
                }
            }
            summary.text = format!("{}: {}", account::summary_label(window), summary.text);
            summary
        })
        .collect();
    if selected.iter().any(|key| key == "credits")
        && let Some(credits) = &snapshot.credits
    {
        chips.push(Chip {
            text: format!("Extra: {}", credits.summary()),
            when: None,
            usage_fraction: None,
            tone: if is_stale(snapshot, now) {
                ChipTone::Stale
            } else {
                ChipTone::Current
            },
            known: true,
            tooltip: RichTip::new(name.to_owned()).row(TipRow::new("Extra", credits.summary())),
        });
    }
    let shown: Vec<String> = snapshot
        .windows
        .iter()
        .map(|window| preview_window_key(provider, window))
        .chain(snapshot.credits.is_some().then(|| "credits".to_owned()))
        .collect();
    let missing: Vec<String> = selected
        .iter()
        .filter(|row| !shown.contains(row))
        .map(|row| preview_row_name(row))
        .collect();
    if missing.is_empty() {
        return chips;
    }
    // A selection the account no longer reports - a limit the provider
    // dropped or renamed - leaves its headline in the bar rather than none.
    if chips.is_empty() {
        let mut summary = chip_with_window(
            account,
            name,
            now,
            |snapshot| snapshot.lead_window(now),
            false,
            mode,
        );
        if let Some(window) = snapshot.lead_window(now) {
            summary.text = format!("{}: {}", account::summary_label(window), summary.text);
        }
        chips.push(summary);
    }
    chips[0].tooltip = chips[0].tooltip.clone().note(format!(
        "{} {} not reported for this account",
        missing.join(", "),
        if missing.len() == 1 { "is" } else { "are" },
    ));
    chips
}

fn chip(account: &AccountState, name: &str, now: Millis, mode: AccountUsageDisplay) -> Chip {
    let mut summary = chip_with_window(
        account,
        name,
        now,
        |snapshot| snapshot.lead_window(now),
        false,
        mode,
    );
    // An account's main pool needs no name. A special allowance leads only
    // where the account has nothing else, and then which models it is for is
    // half of what it says.
    if summary.usage_fraction.is_some()
        && let Some(window) = account
            .headline(now)
            .filter(|window| account::is_special_allowance(window))
    {
        summary.text = format!("{}: {}", window.label, summary.text);
    }
    summary
}

/// An account as a row of an account picker sums it up: as its chip does,
/// though naming the window it leads with, since the rows of different
/// accounts may lead with different windows.
fn choice_chip(account: &AccountState, now: Millis, mode: AccountUsageDisplay) -> Chip {
    let (window, mut summary) = choice_figure(account, now, mode);
    if let Some(window) = window {
        summary.text = format!("{window}: {}", summary.text);
    }
    summary
}

/// What [`choice_chip`] says, with the name of the window apart from its
/// figure, for a row that may have to cut the name short.
fn choice_figure(
    account: &AccountState,
    now: Millis,
    mode: AccountUsageDisplay,
) -> (Option<&str>, Chip) {
    let summary = chip_with_window(
        account,
        account.name(),
        now,
        |snapshot| snapshot.lead_window(now),
        false,
        mode,
    );
    let window = account
        .headline(now)
        .filter(|_| summary.usage_fraction.is_some())
        // An account that is out waits for all of its limits.
        .filter(|window| {
            account::is_special_allowance(window)
                || !account
                    .usage()
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| is_out(snapshot, Some(*window), now))
        });
    (window.map(account::summary_label), summary)
}

fn refilled_chip(account: &AccountState, name: &str, mode: AccountUsageDisplay) -> Chip {
    let mut tooltip = RichTip::new(name.to_owned()).note("Usage refilled since the last check");
    if let Some(failure) = &account.usage().failure {
        tooltip = tooltip.error(format!("Last check failed: {failure}"));
    }
    Chip {
        text: "Refilled".into(),
        when: None,
        usage_fraction: Some(usage_figure(0.0, mode).fraction),
        tone: ChipTone::Stale,
        known: true,
        tooltip,
    }
}

fn chip_with_window(
    account: &AccountState,
    name: &str,
    now: Millis,
    window_of: impl Fn(&UsageSnapshot) -> Option<&UsageWindow>,
    for_model: bool,
    mode: AccountUsageDisplay,
) -> Chip {
    let Some(snapshot) = &account.usage().snapshot else {
        return match &account.usage().failure {
            // Nothing is known of the account's usage, least of all that the
            // provider has none to give. The popover offers Try again.
            Some(failure) => Chip {
                text: "Check failed".into(),
                when: None,
                usage_fraction: None,
                tone: ChipTone::Stale,
                known: false,
                tooltip: RichTip::new(format!("cagents could not check {name}: {failure}"))
                    .note("Click to try again"),
            },
            None => Chip {
                text: "Checking…".into(),
                when: None,
                usage_fraction: None,
                tone: ChipTone::Stale,
                known: false,
                tooltip: RichTip::new(format!("Checking {name} usage…")),
            },
        };
    };
    let window = window_of(snapshot);
    let status = snapshot.summary_status(now);
    match snapshot.status {
        UsageStatus::NeedsLogin => Chip {
            text: "Signed out".into(),
            when: None,
            usage_fraction: None,
            tone: ChipTone::Attention,
            known: true,
            tooltip: RichTip::new(format!("{name} is signed out. Sign in to see its usage.")),
        },
        UsageStatus::Unavailable => Chip {
            text: if snapshot.plan_unused() || snapshot.payer_unknown() {
                snapshot.off_plan_label().into()
            } else if account.usage().identity.is_some() {
                "No usage reported".into()
            } else {
                "Unavailable".into()
            },
            when: None,
            usage_fraction: None,
            tone: ChipTone::Stale,
            known: false,
            tooltip: RichTip::new(
                snapshot
                    .detail
                    .clone()
                    .unwrap_or_else(|| format!("{name} reports no usage")),
            ),
        },
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
            if snapshot.limited_beyond(window, now) =>
        {
            Chip {
                // Without limits to show, it is limited only by a login with
                // no allowance at all, not one that will reset.
                text: if account.shows_limits() {
                    out_of_usage(snapshot, window, for_model, now)
                } else {
                    "No usage available".into()
                },
                when: None,
                usage_fraction: None,
                tone: if is_stale(snapshot, now) || account.usage().failure.is_some() {
                    ChipTone::Stale
                } else if window.is_some() {
                    ChipTone::Exhausted
                } else {
                    ChipTone::Attention
                },
                known: true,
                // Only a window-less limit says why in its detail; another
                // limit's detail describes its windows, not the limit.
                tooltip: RichTip::new(
                    snapshot
                        .detail
                        .clone()
                        .filter(|_| window.is_none())
                        .unwrap_or_else(|| format!("{name} reports usage is limited")),
                ),
            }
        }
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
            if window.is_none() && snapshot.refilled(now) =>
        {
            refilled_chip(account, name, mode)
        }
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited => {
            let Some(window) = window else {
                if let Some(reason) = unread_limits(account.account.provider, snapshot) {
                    return Chip {
                        text: "Limits unavailable".into(),
                        when: None,
                        usage_fraction: None,
                        tone: ChipTone::Stale,
                        known: false,
                        tooltip: RichTip::new(name.to_owned()).note(reason),
                    };
                }
                return if account.shows_limits() {
                    Chip {
                        text: "No limits".into(),
                        when: None,
                        usage_fraction: None,
                        tone: ChipTone::Current,
                        known: false,
                        tooltip: RichTip::new(format!(
                            "{name} reports no usage limits for this account"
                        )),
                    }
                } else {
                    let (text, why) = unreported_limits(account);
                    Chip {
                        text: format!("Limits {text}"),
                        when: None,
                        usage_fraction: None,
                        tone: ChipTone::Current,
                        known: false,
                        tooltip: RichTip::new(format!("{name} is signed in. {why}")),
                    }
                };
            };
            let figure = usage_figure(window.used, mode);
            let now_seconds = unix_seconds(now);
            let remaining = window
                .resets_at
                .filter(|reset| *reset > now_seconds)
                .map(|reset| {
                    format!(
                        "resets in {}",
                        account::format_remaining(reset - now_seconds)
                    )
                });
            let as_of = updated(snapshot, window, now);
            // Out of usage already says until when.
            let (text, when) = if is_out(snapshot, Some(window), now) {
                (
                    out_of_usage(snapshot, Some(window), for_model, now),
                    as_of.clone(),
                )
            } else {
                (figure.text.clone(), as_of.clone().or(remaining))
            };
            let mut tooltip = RichTip::new(name.to_owned()).rows(
                snapshot
                    .ordered_windows()
                    .into_iter()
                    .map(|listed| window_row_at(snapshot, listed, now, mode)),
            );
            if status == UsageStatus::Limited {
                tooltip = tooltip.note("Limited until it resets.");
            }
            if let Some(as_of) = as_of.as_ref() {
                tooltip = tooltip.note(format!("Figures {as_of}"));
            }
            if account.account.provider == Provider::Claude
                && snapshot
                    .windows
                    .iter()
                    .any(|w| w.kind == account::WindowKind::Session)
            {
                tooltip = tooltip.note("Claude calls the 5-hour limit the session limit.");
            }
            // The row greys these figures once a check fails; the status bar
            // says the same rather than presenting them as current.
            if let Some(failure) = &account.usage().failure {
                tooltip = tooltip.error(format!("Last check failed: {failure}"));
            }
            let tone = account.usage_tone(window, now);
            Chip {
                text,
                when,
                usage_fraction: Some(figure.fraction),
                tone,
                known: true,
                tooltip,
            }
        }
    }
}

/// A usage window as a tooltip row: its figure, and when it resets. A reset
/// within the day reads as a countdown; a later one, as the day it falls on,
/// since the status bar already counts it down.
fn window_row(
    window: &UsageWindow,
    mode: AccountUsageDisplay,
    now_seconds: i64,
) -> TipRow<'static> {
    TipRow::new(
        account::display_window_label(window).into_owned(),
        usage_figure(window.used, mode).text,
    )
    .detail_maybe(window.resets_at.filter(|at| *at > now_seconds).map(|at| {
        if at - now_seconds < 86_400 {
            format!("resets in {}", account::format_remaining(at - now_seconds))
        } else {
            format!("resets {}", account::format_local_moment(at, now_seconds))
        }
    }))
}

fn window_row_at(
    snapshot: &UsageSnapshot,
    window: &UsageWindow,
    now: Millis,
    mode: AccountUsageDisplay,
) -> TipRow<'static> {
    if snapshot.window_has_reset(window, now) {
        TipRow::new(
            account::display_window_label(window).into_owned(),
            "Refilled",
        )
        .detail("since the last check")
    } else {
        window_row(window, mode, unix_seconds(now))
    }
}

/// Where new work starts, for the tags in the pane and switcher.
pub(super) struct StartsNewWork {
    /// The account it starts on now.
    account: AccountId,
    /// The account the reader set as the default, which new work leaves
    /// only while it is out. None while cagents chooses.
    default: Option<AccountId>,
    /// Whether that default is out for want of a sign-in, rather than of
    /// usage.
    default_signed_out: bool,
}

impl StartsNewWork {
    /// The reader's default alone, where it says nothing of where new work
    /// starts now.
    fn default_only(self) -> Option<Self> {
        self.default.map(|default| Self {
            account: default.clone(),
            default: Some(default),
            default_signed_out: self.default_signed_out,
        })
    }

    /// Whether new work starts on `id` by cagents' choice, rather than the
    /// reader's.
    pub(super) fn chose(&self, id: &AccountId) -> bool {
        &self.account == id && self.default.as_ref() != Some(id)
    }

    /// What `id` has to do with new work, if the reader chose it for that or
    /// new work starts on it.
    pub(super) fn why(&self, id: &AccountId) -> Option<&'static str> {
        let used = &self.account == id;
        match &self.default {
            // The daemon compares every account when a conversation starts, so
            // only a terminal is sure to start here.
            None => used.then_some(
                "cagents picks the account for each new chat by what every account has left. Terminals start on this one until it runs out.",
            ),
            Some(default) if default == id => Some(
                if used {
                    "New chats start on this account. While it is out, they start on another."
                } else if self.default_signed_out {
                    "This account isn't signed in, so new chats start on another until it is."
                } else {
                    "This account is out, so new chats start on another until it has usage again."
                },
            ),
            Some(_) => used.then_some(
                if self.default_signed_out {
                    "The account you chose for new chats isn't signed in, so they start here until it is."
                } else {
                    "The account you chose for new chats is out, so they start here until it has usage again."
                },
            ),
        }
    }

    /// Why new work starts on another account than the reader's default,
    /// where it does and `id` is either of the two.
    fn rerouted(&self, id: &AccountId) -> Option<&'static str> {
        self.default
            .as_ref()
            .is_some_and(|default| default != &self.account)
            .then(|| self.why(id))?
    }
}

/// What a conversation's footer shows of the account it runs on: the leading
/// weekly allowance of the models it uses, as a ring in place of an avatar,
/// with any warning shorter limit beside it and every window and limit reset
/// behind it in words.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct AccountGauge {
    /// The ring's fill, as the usage display setting states the window:
    /// what is left, or what is used.
    pub fraction: f32,
    pub tone: ChipTone,
    /// Whether the account has nothing left on its leading allowance, also
    /// where that was read long ago.
    pub out: bool,
    /// The ring's window and figure, such as `Weekly usage: 48% left`, for a
    /// reader who hears the ring rather than sees it.
    pub label: String,
    /// The shorter limit on the same models when it is next to its end
    /// (`> BUDGET_CRITICAL`) or used up, shown beside the ring without a ring
    /// of its own.
    pub shorter_warning: Option<(String, ChipTone)>,
    /// A row for each window and each kind of limit reset available.
    pub rows: Vec<TipRow<'static>>,
    /// What to know before trusting the rows, in its tone: a limit, an old
    /// check, a failed one.
    pub notes: Vec<(String, crate::interaction::TipTone)>,
}

impl AccountGauge {
    /// The rows and notes as plain text, one to a line.
    #[cfg(test)]
    fn text(&self) -> String {
        self.detail(RichTip::new(""))
            .plain()
            .split_once('\n')
            .map_or_else(String::new, |(_, rest)| rest.to_owned())
    }

    /// `tip` with this gauge's rows and notes beneath its title.
    pub fn detail(&self, tip: RichTip<'static>) -> RichTip<'static> {
        self.notes
            .iter()
            .fold(tip.rows(self.rows.iter().cloned()), |tip, (note, tone)| {
                tip.note_in(note.clone(), *tone)
            })
    }
}

/// The gauge of `account` as of `now`, or `None` while there is no current
/// figure to draw: before its first check, while it is signed out, or when
/// its provider reports no windows.
///
/// The ring takes the window every summary of the account leads with (see
/// [`UsageSnapshot::lead_window`]); the rest are listed beneath it in
/// canonical order (week, shorter limit, then special allowances). A window
/// whose reset time has passed since its figure was read is listed as refilled.
fn account_gauge(
    account: &AccountState,
    now: Millis,
    mode: AccountUsageDisplay,
) -> Option<AccountGauge> {
    account_gauge_for_focus(account, account::AllowanceFocus::Main, now, mode)
}

/// Like [`account_gauge`], showing `focus`'s pool when reported (such as
/// Antigravity's third-party pool for a chat on a Claude or GPT model).
fn account_gauge_for_focus(
    account: &AccountState,
    focus: account::AllowanceFocus,
    now: Millis,
    mode: AccountUsageDisplay,
) -> Option<AccountGauge> {
    let snapshot = account.usage().snapshot.as_ref()?;
    if !matches!(
        snapshot.status,
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
    ) {
        return None;
    }
    let for_model = focus != account::AllowanceFocus::Main;
    let now_seconds = unix_seconds(now);
    let summary = snapshot.summary_for(focus, now);
    let lead = summary.lead;
    let refilled = summary.refilled;
    // As the status bar's chip reads it: a provider that says ordinary use is
    // not allowed without any spent window explaining it is limited whatever
    // the figures say.
    let limited = summary.limited_beyond;
    let old = lead.map_or_else(
        || usage_is_old(snapshot, now),
        |window| window_is_stale(snapshot, window, now),
    );
    // Every window refilled since the check leaves no current figure: they
    // are as good as unused, but only the next check can say so.
    let stale = old || account.usage().failure.is_some() || (lead.is_none() && !limited);
    if lead.is_none() && !limited && !refilled {
        return None;
    }
    let tone = if stale {
        ChipTone::Stale
    } else if limited {
        ChipTone::Exhausted
    } else {
        lead.map_or(ChipTone::Stale, |window| account.usage_tone(window, now))
    };
    let shorter_warning = shorter_summary_from(account, snapshot, summary, now, mode)
        .filter(|shorter| shorter.warns)
        .map(|shorter| (shorter.text, shorter.tone));
    // Week first, then the shorter limit, then special allowances (putting
    // this chat's pool first when it runs on a special pool).
    let mut rows: Vec<_> = snapshot
        .ordered_windows_for(focus)
        .into_iter()
        .map(|window| window_row_at(snapshot, window, now, mode))
        .collect();
    // Each kind of reset is a row of its own: what it clears, how many, and
    // when the first expires and whether it can be spent.
    rows.extend(
        account::resets::inventory_groups(
            &snapshot.resets,
            snapshot.unread_resets().is_some(),
            now_seconds,
        )
        .into_iter()
        .map(|group| {
            let scope = account::resets::inventory_scope(&group.scopes);
            let mut letters = scope.chars();
            let label = format!(
                "{}{} reset{}",
                letters
                    .next()
                    .map(|first| first.to_uppercase().to_string())
                    .unwrap_or_default(),
                letters.as_str(),
                if group.count == 1 { "" } else { "s" }
            );
            let row = TipRow::new(label, group.count.to_string());
            let parts: Vec<_> = [
                account::resets::inventory_age(&group, now_seconds),
                account::resets::inventory_expiry(&group, now_seconds),
            ]
            .into_iter()
            .flatten()
            .collect();
            let expiry = (!parts.is_empty()).then(|| parts.join(" · "));
            match group.availability.qualifier(now_seconds) {
                None => row.detail_maybe(expiry),
                Some(qualifier) => {
                    let detail = match expiry {
                        Some(expiry) => format!("{qualifier} · {expiry}"),
                        None => qualifier.into_owned(),
                    };
                    row.detail(detail).secondary()
                }
            }
        }),
    );
    let mut notes = Vec::new();
    if limited {
        notes.push((
            "This account can't be used until a limit resets.".to_owned(),
            TipTone::Primary,
        ));
    }
    if old {
        let observed_at = lead.map_or(snapshot.observed_at, |window| {
            snapshot.window_observed_at(window)
        });
        if let Some(observed_at) = crate::ui_controls::recorded_ms(observed_at) {
            notes.push((
                format!(
                    "Updated {}",
                    crate::ui_controls::Calendar::at_unix_ms(now)
                        .recent(observed_at)
                        .in_sentence()
                ),
                TipTone::Secondary,
            ));
        }
    }
    if let Some(failure) = &account.usage().failure {
        notes.push((format!("Last check failed: {failure}"), TipTone::Error));
    }
    if account.account.provider == Provider::Claude
        && snapshot
            .windows
            .iter()
            .any(|w| w.kind == account::WindowKind::Session)
    {
        notes.push((
            "Claude calls the 5-hour limit the session limit.".to_owned(),
            TipTone::Secondary,
        ));
    }
    // In the words the status bar and the pickers use.
    let out = || {
        if account.shows_limits() {
            out_of_usage(snapshot, lead, for_model, now)
        } else {
            "No usage available".to_owned()
        }
    };
    let (fraction, mut label) = match lead {
        Some(lead) => {
            let figure = usage_figure(lead.used, mode);
            (
                figure.fraction,
                format!("{} usage: {}", account::summary_label(lead), figure.text),
            )
        }
        // A limit with no figure reads as an empty allowance.
        None if limited => (usage_figure(1.0, mode).fraction, out()),
        // Refilled windows read as full ones until the next check.
        None => (
            usage_figure(0.0, mode).fraction,
            "Usage refilled since last checked".to_owned(),
        ),
    };
    if let Some((words, _)) = &shorter_warning {
        label = format!("{label}, {words}");
    }
    if lead.is_some() && is_out(snapshot, lead, now) {
        label = format!("{}, {label}", out());
    }
    if stale && lead.is_some() {
        label.push_str(", not current");
    }
    Some(AccountGauge {
        fraction,
        tone,
        out: limited || tone == ChipTone::Exhausted,
        label,
        shorter_warning,
        rows,
        notes,
    })
}

/// What a reader signing in to Antigravity is told about its telemetry: the
/// sign-in runs with it off, but Google keeps the setting with the account.
const ANTIGRAVITY_TELEMETRY_NOTE: &str = "Google stores \u{201c}Enable Telemetry\u{201d} with the signed-in account; turn it off in agy's /config.";

/// "a" or "an" before the provider's name, capitalized at a sentence start.
fn article(provider: Provider, capital: bool) -> &'static str {
    match (provider == Provider::Antigravity, capital) {
        (true, true) => "An",
        (true, false) => "an",
        (false, true) => "A",
        (false, false) => "a",
    }
}

/// The terminal that runs `account`'s login command: the CLI at `program`,
/// the same executable the probes run, started in the reader's home - not in
/// a project, whose own CLI settings have no business in a login.
///
/// `auth` and `login` are account management, which the launch recognizer
/// does not take for an agent conversation.
#[cfg(test)]
fn login_launch(
    account: &Account,
    program: &Path,
    home: PathBuf,
    device: bool,
) -> Option<LaunchRecipe> {
    login_launch_with_path(
        account,
        program,
        home,
        device,
        probe::current_search_path().as_deref(),
    )
}

fn login_launch_with_path(
    account: &Account,
    program: &Path,
    home: PathBuf,
    device: bool,
    search_path: Option<&std::ffi::OsStr>,
) -> Option<LaunchRecipe> {
    let command = login_arguments(account.provider, device)?;
    let mut environment = BTreeMap::new();
    // The CLI was found on the search path the reader's shell sets up, and
    // runs with it, as the probes run it.
    if let Some(path) = search_path.and_then(|path| path.to_str()) {
        environment.insert("PATH".into(), path.to_owned());
    }
    let mut recipe = LaunchRecipe {
        unset_environment: account
            .credential_overrides()
            .iter()
            .map(|name| (*name).into())
            .collect(),
        // Muse's `muse` may be a wrapper that cannot run `login`.
        program: account.provider.subcommand_program(
            program.to_str()?,
            &home,
            search_path
                .and_then(|path| path.to_str())
                .unwrap_or_default(),
        ),
        arguments: command
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
        working_directory: home,
        environment,
    };
    account.bind_home(&mut recipe).ok()?;
    Some(recipe)
}

/// The provider sign-ins running in open terminals, as of a workspace and
/// an account list, so a frame asks whether an account is signing in without
/// passing over every card or resolving any account's home.
#[derive(Default)]
pub(super) struct SignIns {
    /// The workspace the sign-ins were read from. Holding it weakly pins its
    /// allocation, so a changed workspace always has a different address.
    source: std::sync::Weak<WorkspaceState>,
    /// The [`Accounts`] revision each sign-in's accounts were matched at.
    accounts: u64,
    running: Vec<RunningSignIn>,
    /// The pane each open sign-in was started from, which it leads back to.
    returns: HashMap<CardId, CardId>,
    /// The account a conversation just asked to sign in, and that
    /// conversation, until the sign-in's terminal opens.
    asked_in: Option<(AccountId, CardId)>,
    returned: Option<sign_in_return::Returned>,
    /// The open sign-ins that didn't finish and no longer need to.
    settled: HashMap<CardId, sign_in_return::Settled>,
}

/// An open terminal whose sign-in process has not ended.
struct RunningSignIn {
    card: CardId,
    launch: LaunchRecipe,
    /// The listed accounts it signs in to (see [`signs_in`]).
    accounts: Vec<Account>,
}

#[cfg(test)]
thread_local! {
    static SIGN_IN_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times this thread has passed over every card for the sign-ins
/// running in them.
#[cfg(test)]
pub(super) fn sign_in_scans() -> usize {
    SIGN_IN_SCANS.with(std::cell::Cell::get)
}

/// Whether the sign-in `recipe` signs `account` in: whether it names the
/// account's home, as every sign-in on an account with a home of its own
/// does, and one started before cagents stopped exporting the system default
/// did; or names none, as one on the system account does (see
/// [`Account::launch_home`]).
fn signs_in(account: &Account, recipe: &LaunchRecipe) -> bool {
    // Another provider's login signs in none of this one's accounts, though
    // neither names a home.
    if sign_in_provider(recipe) != Some(account.provider) {
        return false;
    }
    // Antigravity names the home it signs in to on its command line; naming
    // none signs in the system account.
    if account.provider == Provider::Antigravity {
        return match antigravity::selected_home(&recipe.arguments) {
            Ok(Some(named)) => resolved_home(account).as_deref() == Some(named),
            Ok(None) => account.is_system(),
            Err(_) => false,
        };
    }
    // A provider without a home of its own, as Muse, has only its system
    // account, which every one of its sign-ins signs in.
    let Some(variable) = account::home_variable(account.provider) else {
        return account.is_system();
    };
    let named = recipe
        .environment
        .get(variable)
        .filter(|value| !value.is_empty() && !recipe.unset_environment.contains(variable))
        .map(PathBuf::from);
    match named {
        Some(named) => resolved_home(account) == Some(named),
        // An unset home is the CLI's default, which only a system account
        // exporting no home of its own resolves (as `ProviderChoices::running`).
        None => {
            account.is_system()
                && (!recipe.unset_environment.contains(variable) || launch_home(account).is_none())
        }
    }
}

/// Whether the sign-in terminal `session` ended with its login finished:
/// its CLI exited cleanly, rather than being closed or failing.
pub(super) fn signed_in(session: &TerminalSession) -> bool {
    let exit = match &session.continuity {
        TerminalContinuity::RelaunchAvailable {
            last_exit: Some(exit),
            ..
        }
        | TerminalContinuity::Exited { last_exit: exit } => exit,
        _ => return false,
    };
    exit.code == Some(0) && exit.signal.is_none()
}

#[cfg(test)]
thread_local! { static HOME_RESOLUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// How many times this thread has resolved an account's home from the
/// process environment.
#[cfg(test)]
pub(super) fn home_resolutions() -> usize {
    HOME_RESOLUTIONS.with(std::cell::Cell::get)
}

/// [`Account::resolved_home`], which reads the process environment.
fn resolved_home(account: &Account) -> Option<PathBuf> {
    #[cfg(test)]
    HOME_RESOLUTIONS.with(|count| count.set(count.get() + 1));
    account.resolved_home()
}

fn linked_home_basename(home: &Path) -> Option<&std::ffi::OsStr> {
    if home.file_name().is_some_and(|name| name == "home") {
        home.parent()?.file_name()
    } else {
        home.file_name()
    }
}

/// [`Account::launch_home`], which reads the process environment.
fn launch_home(account: &Account) -> Option<PathBuf> {
    #[cfg(test)]
    HOME_RESOLUTIONS.with(|count| count.set(count.get() + 1));
    account.launch_home()
}

/// The home a launch recipe points its provider's CLI at.
enum RecipeHome<'a> {
    /// It unsets the home, so the CLI resolves its default.
    Default,
    /// It names none, so the CLI is given whatever cagents itself was
    /// started with.
    Inherited,
    Named(&'a Path),
}

impl<'a> RecipeHome<'a> {
    /// `None` for a provider without a home variable.
    fn of(provider: Provider, recipe: &'a LaunchRecipe) -> Option<Self> {
        if provider == Provider::Antigravity {
            // Its home is an option of its command: without one it resolves
            // its own default, and an unreadable one belongs to no account.
            return match antigravity::selected_home(&recipe.arguments).ok()? {
                Some(home) => Some(Self::Named(home)),
                None => Some(Self::Default),
            };
        }
        let variable = account::home_variable(provider)?;
        if recipe.unset_environment.contains(variable) {
            return Some(Self::Default);
        }
        Some(
            recipe
                .environment
                .get(variable)
                .filter(|value| !value.is_empty())
                .map_or(Self::Inherited, |home| Self::Named(Path::new(home))),
        )
    }
}

/// Whether `recipe` names a home for `provider` itself, as every launch on an
/// account with a home of its own does, rather than leaving the CLI to resolve
/// its default.
fn names_home(provider: Provider, recipe: &LaunchRecipe) -> bool {
    match account::home_variable(provider) {
        Some(variable) => recipe.environment.contains_key(variable),
        // A terminal may run something else, which has no such option.
        None => {
            Provider::launched(recipe).is_some_and(|(launched, _)| launched == provider)
                && antigravity::selected_home(&recipe.arguments).is_ok_and(|home| home.is_some())
        }
    }
}

/// The account state, with the choices every conversation's account picker
/// offers derived from it.
///
/// Each view of a conversation offers its provider's accounts, and working
/// those out names every account and resolves its home from the process
/// environment, which is too much to do on every frame. They are derived on
/// the first read after the state last changed instead: reaching the state
/// mutably forgets them, so no change can leave a picker offering what was.
/// The process environment they read is settled before the window starts
/// (see [`account::detach_inherited_selections`]).
#[derive(Default)]
pub(super) struct Accounts {
    state: State,
    /// Counts the times the state was reached mutably, so a value derived
    /// from it can tell it may have changed (see [`SignIns`]).
    revision: u64,
    /// One for each way [`AccountUsageDisplay`] states usage, which the
    /// settings choose between.
    choices: [std::cell::OnceCell<Choices>; AccountUsageDisplay::ALL.len()],
}

impl From<State> for Accounts {
    fn from(state: State) -> Self {
        Self {
            state,
            revision: 0,
            choices: Default::default(),
        }
    }
}

impl std::ops::Deref for Accounts {
    type Target = State;

    fn deref(&self) -> &State {
        &self.state
    }
}

impl std::ops::DerefMut for Accounts {
    fn deref_mut(&mut self) -> &mut State {
        for choices in &mut self.choices {
            choices.take();
        }
        self.revision = self.revision.wrapping_add(1);
        &mut self.state
    }
}

impl Accounts {
    /// Differs whenever the accounts may have changed.
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether the registry changed since this was last asked. Every update
    /// asks, so unlike other changes to the state this one keeps the revision
    /// and the choices, which don't depend on it.
    pub(super) fn take_registry_changed(&mut self) -> bool {
        std::mem::take(&mut self.state.registry_changed)
    }

    /// Records the card revision `sync_installs` last scanned without bumping
    /// the account revision or clearing derived choices. Returns `true` if the
    /// revision changed and a scan is needed.
    pub(super) fn note_installs_cards_revision(&mut self, revision: u64) -> bool {
        if self.state.installs_cards_revision == Some(revision) {
            return false;
        }
        self.state.installs_cards_revision = Some(revision);
        true
    }

    fn choices(&self, display: AccountUsageDisplay) -> &Choices {
        let slot = match display {
            AccountUsageDisplay::Left => 0,
            AccountUsageDisplay::Used => 1,
        };
        self.choices[slot].get_or_init(|| Choices::of(&self.state, display))
    }

    /// Derives the choices as `display` states usage, so the next frame
    /// reads them rather than working them out.
    pub(super) fn settle_choices(&self, display: AccountUsageDisplay) {
        self.choices(display);
    }
}

/// What the conversations of each provider whose accounts cagents can tell
/// apart could run on.
struct Choices(BTreeMap<Provider, ProviderChoices>);

impl Choices {
    fn of(state: &State, display: AccountUsageDisplay) -> Self {
        Self(
            Account::PROVIDERS
                .into_iter()
                .map(|provider| (provider, ProviderChoices::of(state, provider, display)))
                .collect(),
        )
    }

    /// The usage its account menu states of one account, without its plan. The
    /// shorter limit is named only where it is what stops work.
    fn left(&self, provider: Provider, id: &AccountId) -> Option<String> {
        let choices = self.0.get(&provider)?;
        let account = choices.accounts.iter().find(|account| account.id == *id)?;
        let shorter = account.shorter.as_ref().filter(|shorter| shorter.warns);
        let left: Vec<_> = account
            .left
            .as_deref()
            .into_iter()
            .chain(shorter.map(|shorter| shorter.text.as_str()))
            .collect();
        (!left.is_empty()).then(|| left.join(" · "))
    }
}

/// One provider's accounts as a conversation's account picker offers them,
/// with the homes that tell which of them a conversation runs on.
struct ProviderChoices {
    provider: Provider,
    /// Every account of the provider in list order, archived ones too,
    /// which a conversation can still be running on.
    accounts: Vec<Choice>,
    /// The places of `accounts` in the order they are offered: by name.
    order: Vec<usize>,
    /// The first account at each home.
    by_home: BTreeMap<PathBuf, usize>,
    system: Option<usize>,
    /// Whether the system account exports a home of its own (see
    /// [`Account::launch_home`]).
    system_exports_home: bool,
    /// How many listed accounts are present.
    present: usize,
}

/// How long an account's leading limit has until it resets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResetCountdown {
    /// Such as `resets in 2d 16h`.
    pub text: String,
    /// Which limit it is of and the moment, such as `5-hour: resets 18:00`.
    pub tip: String,
}

#[derive(Debug)]
struct Choice {
    id: AccountId,
    label: String,
    /// Its plan, and then what is `left`.
    detail: String,
    /// Its usage in words, where that is known, with its age if that is old.
    left: Option<String>,
    /// The shorter limit on the same models as the leading window, shown
    /// beside `detail` without a ring of its own.
    shorter: Option<ShorterSummary>,
    /// How long the leading window has until it resets, unless `detail` says
    /// when already.
    resets_in: Option<ResetCountdown>,
    usage_fraction: Option<f32>,
    /// The readings on the row, leading window first, so an older forecast
    /// isn't shown beside a new figure.
    readings: [Option<forecast::Reading>; 2],
    /// Why there is no `usage_fraction`.
    unread: Option<String>,
    tone: ChipTone,
    /// What a conversation running on the account shows of it.
    gauge: Option<AccountGauge>,
    /// For an Antigravity conversation running on a third-party model (Claude
    /// or GPT), the gauge of that pool instead of Gemini's.
    third_party_gauge: Option<AccountGauge>,
    listed: bool,
    present: bool,
    system: bool,
    /// Whether no other login contradicts this one (see
    /// [`State::login_conflict`]), which its usage reset needs.
    conflict_free: bool,
}

impl ProviderChoices {
    fn of(state: &State, provider: Provider, display: AccountUsageDisplay) -> Self {
        let mut choices = Self {
            provider,
            accounts: Vec::new(),
            order: Vec::new(),
            by_home: BTreeMap::new(),
            system: None,
            system_exports_home: false,
            present: 0,
        };
        let accounts = state
            .accounts
            .iter()
            .filter(|account| account.account.provider == provider);
        for (index, account) in accounts.enumerate() {
            if let Some(home) = resolved_home(&account.account) {
                choices.by_home.entry(home).or_insert(index);
            }
            let system = account.account.is_system();
            if system && choices.system.is_none() {
                choices.system = Some(index);
                choices.system_exports_home = launch_home(&account.account).is_some();
            }
            let listed = state.listed(account);
            if listed && account.usage().present {
                choices.present += 1;
            }
            let snapshot = account.usage().snapshot.as_ref();
            let summary = snapshot.map(|snapshot| snapshot.summary(state.now_ms));
            let window = summary.and_then(|summary| summary.lead);
            let off_plan = snapshot.filter(|snapshot| snapshot.plan_unused());
            let mut detail = Vec::new();
            if let Some(plan) = account.plan().filter(|_| off_plan.is_none()) {
                detail.push(plan);
            }
            // Its login may still pay, so its figures stay.
            if let Some(snapshot) = snapshot.filter(|snapshot| snapshot.payer_unknown()) {
                detail.push(snapshot.off_plan_label().into());
            }
            let limited = summary.is_some_and(|summary| summary.limited_beyond);
            let out = snapshot
                .filter(|snapshot| is_out(snapshot, window, state.now_ms))
                .map(|snapshot| out_of_usage(snapshot, window, false, state.now_ms));
            // Windows that have all refilled read as unused, as the chip and
            // the ring read them, until the next check gives their figures.
            let refilled = window.is_none() && summary.is_some_and(|summary| summary.refilled);
            let usage = window
                .map(|window| usage_figure(window.used, display))
                .or_else(|| refilled.then(|| usage_figure(0.0, display)));
            let tone = window.map_or(ChipTone::Stale, |window| {
                account.usage_tone(window, state.now_ms)
            });
            let shorter =
                snapshot
                    .zip(summary)
                    .filter(|_| out.is_none())
                    .and_then(|(snapshot, summary)| {
                        shorter_summary_from(account, snapshot, summary, state.now_ms, display)
                    });
            // An old figure says its age, as the status bar's list does.
            let age = snapshot
                .zip(window)
                .and_then(|(snapshot, window)| updated(snapshot, window, state.now_ms));
            let resets_in = window
                .filter(|window| {
                    out.is_none()
                        && !limited
                        && window
                            .resets_at
                            .is_some_and(|at| at > unix_seconds(state.now_ms))
                })
                .and_then(|window| {
                    let moment =
                        account::format_local_moment(window.resets_at?, unix_seconds(state.now_ms));
                    Some(ResetCountdown {
                        text: format!("resets in {}", reset_countdown(window, state.now_ms)?),
                        tip: format!("{}: resets {moment}", account::summary_label(window)),
                    })
                });
            let readings = match (snapshot, summary) {
                (Some(snapshot), Some(summary))
                    if !limited
                        && out.is_none()
                        && !matches!(summary.shorter, Some((_, account::ShorterState::Out))) =>
                {
                    [window, summary.shorter.map(|(window, _)| window)]
                        .map(|window| forecast::Reading::of(snapshot, window?))
                }
                _ => [None; 2],
            };
            let left = match (snapshot, window.zip(usage.as_ref())) {
                _ if limited && !account.shows_limits() => Some("No usage available".into()),
                _ if out.is_some() => out,
                // Rows of different accounts may lead with different
                // windows, so each names its own.
                (_, Some((window, figure))) => Some(format!(
                    "{}: {}",
                    account::summary_label(window),
                    figure.text
                )),
                _ if refilled => Some("Refilled".into()),
                (Some(snapshot), None) if snapshot.status == UsageStatus::NeedsLogin => {
                    Some("Signed out".into())
                }
                _ => off_plan.map(|snapshot| snapshot.off_plan_label().to_owned()),
            };
            let left: Vec<_> = left.into_iter().chain(age).collect();
            let left = (!left.is_empty()).then(|| left.join(" · "));
            detail.extend(left.clone());
            let third_party_gauge = (provider == Provider::Antigravity
                && snapshot.is_some_and(|snapshot| {
                    snapshot.windows.iter().any(account::is_special_allowance)
                }))
            .then(|| {
                account_gauge_for_focus(
                    account,
                    account::AllowanceFocus::AntigravityThirdParty,
                    state.now_ms,
                    display,
                )
            })
            .flatten();
            let usage_fraction = usage.filter(|_| !limited).map(|figure| figure.fraction);
            choices.accounts.push(Choice {
                id: account.id.clone(),
                label: state.display_name(account),
                detail: detail.join(" · "),
                left,
                shorter,
                resets_in,
                usage_fraction,
                readings,
                unread: usage_fraction
                    .is_none()
                    .then(|| unread_usage(account, state.now_ms)),
                tone,
                gauge: account_gauge(account, state.now_ms, display),
                third_party_gauge,
                listed,
                present: account.usage().present,
                system,
                conflict_free: state.login_conflict(account).is_none(),
            });
        }
        choices.order = (0..choices.accounts.len()).collect();
        choices
            .order
            .sort_by_cached_key(|index| name_order(&choices.accounts[*index].label));
        choices
    }

    /// Which account a conversation launched as `recipe` runs on.
    fn running(&self, recipe: &LaunchRecipe) -> Option<usize> {
        match RecipeHome::of(self.provider, recipe)? {
            // The CLI resolves its default: the system account's, unless
            // this window's system account names a home of its own.
            RecipeHome::Default => self.system.filter(|_| !self.system_exports_home),
            RecipeHome::Inherited => self.system,
            RecipeHome::Named(chosen) => self.by_home.get(chosen).copied(),
        }
    }
}

/// One account a conversation's composer offers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ChatAccount<'a> {
    pub id: &'a AccountId,
    pub label: &'a str,
    /// The plan and named usage figure, where known.
    pub detail: &'a str,
    /// The shorter limit on the same models, where known.
    pub shorter: Option<&'a ShorterSummary>,
    /// How long its leading window has until it resets, where known and the
    /// reader wants it said.
    pub resets_in: Option<&'a ResetCountdown>,
    pub selected: bool,
    /// The displayed usage fraction of the leading window, for its ring.
    pub usage_fraction: Option<f32>,
    /// Why there is no `usage_fraction`.
    pub unread: Option<&'a str>,
    /// The leading and shorter limits, once forecast.
    forecasts: [Option<&'a WindowForecast>; 2],
    pub tone: ChipTone,
}

impl ChatAccount<'_> {
    /// Where the first limit to run out is heading, in a sentence.
    pub(super) fn outlook(&self) -> Option<String> {
        forecast::outlook(self.forecasts, now_ms() / 1_000)
    }
}

/// The accounts a conversation's composer offers: its provider's present
/// accounts, and the one it runs on whether or not that is.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct AccountChoices<'a> {
    accounts: &'a [Choice],
    /// Their places, in the order they are offered.
    order: &'a [usize],
    current: Option<usize>,
    /// Whether each says how long it has until its limit resets.
    says_reset: bool,
    forecasts: Option<&'a forecast::Forecasts>,
}

impl<'a> AccountChoices<'a> {
    /// Why the current account has no usage, unless its home isn't known.
    pub(super) fn current_unread(self) -> Option<&'a str> {
        self.accounts.get(self.current?)?.unread.as_deref()
    }

    pub(super) fn iter(self) -> AccountChoicesIter<'a> {
        AccountChoicesIter {
            accounts: self.accounts,
            order: self.order.iter(),
            current: self.current,
            says_reset: self.says_reset,
            forecasts: self.forecasts,
        }
    }

    pub(super) fn len(self) -> usize {
        self.iter().count()
    }
}

impl<'a> IntoIterator for AccountChoices<'a> {
    type Item = ChatAccount<'a>;
    type IntoIter = AccountChoicesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub(super) struct AccountChoicesIter<'a> {
    accounts: &'a [Choice],
    order: std::slice::Iter<'a, usize>,
    current: Option<usize>,
    says_reset: bool,
    forecasts: Option<&'a forecast::Forecasts>,
}

impl<'a> Iterator for AccountChoicesIter<'a> {
    type Item = ChatAccount<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let (current, says_reset) = (self.current, self.says_reset);
        let forecasts = self.forecasts;
        let accounts = self.accounts;
        self.order
            .by_ref()
            .map(|index| (*index, &accounts[*index]))
            .find(|(index, choice)| choice.listed && (choice.present || current == Some(*index)))
            .map(|(index, choice)| ChatAccount {
                id: &choice.id,
                label: &choice.label,
                detail: &choice.detail,
                shorter: choice.shorter.as_ref(),
                resets_in: choice.resets_in.as_ref().filter(|_| says_reset),
                selected: current == Some(index),
                usage_fraction: choice.usage_fraction,
                unread: choice.unread.as_deref(),
                forecasts: forecasts
                    .and_then(|forecasts| forecasts.accounts.get(&choice.id))
                    .map_or([None; 2], |forecast| {
                        choice.readings.map(|reading| reading?.forecast(forecast))
                    }),
                tone: choice.tone,
            })
    }
}

/// Whose choice says where a conversation goes while its account is out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HeldBy {
    /// Someone picked the account for the conversation.
    Conversation,
    /// Someone chose the account for the conversation's project.
    Project,
    /// Someone chose another account for the conversation's project, the
    /// only one it can go to.
    ProjectElsewhere,
}

/// The account picker a conversation's composer shows.
#[derive(Debug, Clone, Copy)]
pub(super) struct ChatAccounts<'a> {
    /// What the picker's button says: the chosen account's name.
    pub current: &'a str,
    /// The usage the chosen account has left, where known.
    pub gauge: Option<&'a AccountGauge>,
    /// Whether there is another account to choose. A sole account is shown
    /// only for its usage, and offers no picker.
    pub choosable: bool,
    pub choices: AccountChoices<'a>,
    /// What keeps the conversation on this account, or None where it goes
    /// on under another one while this is out.
    pub held: Option<HeldBy>,
    /// Why a new conversation starts on another account than the reader's
    /// default, where this is that default or the account in its place.
    pub rerouted: Option<&'static str>,
    /// Whether another account can be picked though the conversation has
    /// started.
    pub movable: bool,
    /// The account a started conversation leaves with its next message, by
    /// name, where the one shown was picked for that.
    pub leaves: Option<&'a str>,
}

/// The settings, by name, that the new account at `home` was made without.
/// Reads its files, so never on the interface thread.
fn left_out_names(provider: Provider, system: Option<&Path>, home: &Path) -> Vec<String> {
    account::home::left_out(provider, system, home)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// What to do about settings that kept an account from being added. Trying
/// again wouldn't help.
fn settings_to_correct_first(error: &str) -> Option<String> {
    let file = account::home::settings_to_correct(error)?;
    Some(format!("Correct your {file}, then add the account again."))
}

/// Asks for [`left_out_names`] of a sign-in an earlier run left open.
fn read_left_out(provider: Provider, key: uuid::Uuid, home: PathBuf) -> Task<Message> {
    cosmic::task::future(async move {
        let left_out = tokio::task::spawn_blocking(move || {
            let system = Account::system(provider).resolved_home();
            left_out_names(provider, system.as_deref(), &home)
        })
        .await
        .unwrap_or_default();
        Message::AccountUi(Action::LoginLeftOut { key, left_out })
    })
}

/// Whether another sign-in, or another program, holds what Codex's browser
/// sign-in needs, so that only a code can sign in now.
fn browser_login_blocked() -> Result<bool, String> {
    let path = crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    match check_browser_login_host(&path) {
        Ok(()) => Ok(account::login::check_callback_port().is_err()),
        Err(error) if error == account::login::BUSY => Ok(true),
        Err(error) => Err(error),
    }
}

fn check_browser_login_host(path: &Path) -> Result<(), String> {
    // The daemon may not have started yet. Its atomic spawn reservation is
    // authoritative; this earlier check avoids creating a needless home.
    let mut client = match crate::control::ControlClient::connect(path) {
        Ok(client) => client,
        Err(crate::control::ControlError::Connect(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(());
        }
        Err(error) => return Err(format!("Cannot check existing sign-ins: {error}")),
    };
    if client
        .list()
        .map_err(|error| error.to_string())?
        .iter()
        .any(|descriptor| {
            account::login::is_codex_browser(&descriptor.session.launch)
                && !terminal_ended(&descriptor.session)
        })
    {
        return Err(account::login::BUSY.into());
    }
    Ok(())
}

/// What a sign-in's home answered, when the daemon could not say (`unread`)
/// whether the terminal's browser callback was blocked.
///
/// A home that names who signed in settles the sign-in by itself: a blocked
/// callback signs nothing in, so there is nothing left to read. Only the
/// answer that would delete the home is withheld, since a callback that never
/// ran leaves it signed out as well, and that sign-in is kept and explained
/// rather than discarded. It is asked again once the daemon can be.
fn with_callback_unread(unread: Option<String>, outcome: Outcome) -> Outcome {
    match (unread, &outcome) {
        (
            Some(error),
            Outcome::Answered {
                identity, snapshot, ..
            },
        ) if !probe::confirms_login(identity.as_ref(), snapshot.status) => {
            Outcome::Failed(error.into())
        }
        _ => outcome,
    }
}

fn callback_failed_on_host(terminal: TerminalId) -> Result<bool, String> {
    let path = crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    let mut client =
        crate::control::ControlClient::connect(&path).map_err(|error| error.to_string())?;
    let hosted = client.list().map_err(|error| error.to_string())?;
    // A cancelled and already removed terminal has no failure left to read.
    if !hosted
        .iter()
        .any(|descriptor| descriptor.session.id == terminal)
    {
        return Ok(false);
    }
    client
        .snapshot(terminal)
        .map(|snapshot| account::login::callback_failed(&snapshot.text))
        .map_err(|error| error.to_string())
}

/// The terminal a sign-in card runs.
fn sign_in_terminal(state: Option<&CardState>) -> Option<TerminalId> {
    match &state?.kind {
        CardKind::Terminal(session) => Some(session.id),
        _ => None,
    }
}

/// Which of the sign-ins `watched`, each named with its terminal and the
/// daemon session that terminal was hosted in, have ended by the daemon's
/// account. A terminal the daemon hosts says so itself. One it does not
/// has ended only if the daemon still serves that session and has restored
/// all of it.
fn ended_on_host(
    watched: &[(uuid::Uuid, TerminalId, HostSessionProof)],
) -> Result<Vec<(uuid::Uuid, TerminalId)>, String> {
    let path = crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    let mut client =
        crate::control::ControlClient::connect(&path).map_err(|error| error.to_string())?;
    // Asked first: what it restores meanwhile is then in the list.
    let restored = client.startup_state().map_err(|error| error.to_string())?
        == crate::terminal_ipc::StartupState::Ready;
    let hosted = client.list().map_err(|error| error.to_string())?;
    let session = client.proof().clone();
    Ok(watched
        .iter()
        .filter(|(_, terminal, proof)| {
            match hosted
                .iter()
                .find(|descriptor| descriptor.session.id == *terminal)
            {
                Some(descriptor) => terminal_ended(&descriptor.session),
                None => restored && session == *proof,
            }
        })
        .map(|(key, terminal, _)| (*key, *terminal))
        .collect())
}

// Match process identity, not the continuity variant: the original terminal
// may legitimately exit before its close acknowledgement reaches this window.
fn offstrip_close_matches(state: Option<&CardState>, source: &TerminalSession) -> bool {
    let Some(proof) = source.continuity.live_proof() else {
        return false;
    };
    matches!(state, Some(CardState { kind: CardKind::Terminal(current), existence, .. })
        if existence.is_open()
            && current.id == source.id
            && current.launch == source.launch
            && (current.continuity.live_proof().as_ref() == Some(&proof)
                || matches!(current.continuity,
                    TerminalContinuity::Exited { .. }
                    | TerminalContinuity::RelaunchAvailable { last_exit: Some(_), .. })))
}

/// Closes the hosted `terminal` for good. A daemon that restored it under
/// a session of its own is asked again with that session, so a close is
/// only reported done once the terminal has ended or is gone.
fn stop_hosted(terminal: TerminalId, proof: &HostSessionProof) -> Result<(), String> {
    use super::terminal_close::{CloseOutcome, close_hosted_terminal};
    // Accounts are the primary device's until they follow each device.
    let primary = Ok(crate::device::registry().primary());
    let outcome = match close_hosted_terminal(primary, terminal, proof, true) {
        CloseOutcome::Stale => {
            let path =
                crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
            let mut client =
                crate::control::ControlClient::connect(&path).map_err(|error| error.to_string())?;
            let hosted = client.list().map_err(|error| error.to_string())?;
            match hosted
                .iter()
                .find(|descriptor| descriptor.session.id == terminal)
            {
                None => return Ok(()),
                Some(descriptor) if terminal_ended(&descriptor.session) => return Ok(()),
                Some(descriptor) => match descriptor.session.continuity.live_proof() {
                    Some(current) if current != *proof => {
                        close_hosted_terminal(primary, terminal, &current, true)
                    }
                    _ => CloseOutcome::Stale,
                },
            }
        }
        outcome => outcome,
    };
    match outcome {
        CloseOutcome::Closed | CloseOutcome::ClosedWithBasis(_) => Ok(()),
        CloseOutcome::NotHosted | CloseOutcome::NotHostedWithBasis(_) => Ok(()),
        CloseOutcome::Active(_)
        | CloseOutcome::Stale
        | CloseOutcome::SourceChanged
        | CloseOutcome::Kept(_)
        | CloseOutcome::Unconfirmed { .. } => {
            Err("its terminal is still running and could not be closed".to_owned())
        }
        CloseOutcome::Unreachable(error) => Err(error),
    }
}

/// Abandon only metadata through the selected daemon, with the original
/// pending key. A refusal or uncertain reply never grants file-deletion or
/// completion authority, and never falls back to local storage.
fn abandon_home(
    provider: Provider,
    key: uuid::Uuid,
    request: impl FnOnce(account::remote::Operation) -> Result<Settled, RequestError>,
) -> Result<Option<Registry>, RequestError> {
    match request(account::remote::Operation::Abandon { provider, key })? {
        Settled::Abandoned(Some(registry)) => Ok(Some(registry)),
        _ => Err(RequestError::Failed(
            "The device did not confirm the pending sign-in was abandoned".into(),
        )),
    }
}

/// Registers a signed-in home through the daemon. Registration is idempotent
/// for the key, so it can be sent again as it stands.
fn register_remote(provider: Provider, key: uuid::Uuid) -> Task<Message> {
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            remote_lifecycle(account::remote::Operation::Register { provider, key })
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

/// Abandons only the pending metadata of a sign-in found to be `existing`,
/// as the daemon's duplicate path does, preserving the home's login and
/// history. A refusal before anything was done is reported with `existing`,
/// so it can be sent again without asking the home who it is.
async fn abandon_duplicate(provider: Provider, key: uuid::Uuid, existing: AccountId) -> Message {
    let abandoned = tokio::task::spawn_blocking(move || {
        abandon_home(provider, key, remote_lifecycle::<Settled>)
    })
    .await
    .map_err(|error| RequestError::Failed(error.to_string()))
    .and_then(|result| result);
    match abandoned {
        Err(RequestError::Refused(refusal)) => Message::AccountUi(Action::LoginDuplicateRefused {
            key,
            existing,
            refusal,
        }),
        result => Message::AccountUi(Action::LoginSettled {
            key,
            result: result
                .map(|registry| Settled::Duplicate { existing, registry })
                .map(Box::new),
        }),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
    Popover,
}

/// "Try again" for an account whose last check failed: the one manual
/// check the account surfaces offer, since figures otherwise keep themselves
/// current. While a retry would be refused as too soon after the last, it
/// says so rather than doing nothing.
fn retry_failed_check<'a>(
    account: &AccountState,
    now: Millis,
) -> crate::ui_controls::button::Button<'a, Message> {
    crate::ui_controls::button::quiet(CommonAction::TryAgain.label())
        .on_press_maybe(
            account
                .schedule()
                .manual_ready(now)
                .then(|| Message::AccountUi(Action::Refresh(account.id.clone()))),
        )
        .disabled_reason("Checked moments ago")
}

fn usage_window_row<'a>(
    provider: Provider,
    window: &'a UsageWindow,
    now: Millis,
    tone: ChipTone,
    mode: AccountUsageDisplay,
) -> Element<'a, Message> {
    let figure = usage_figure(window.used, mode);
    let label = account::display_window_label(window).into_owned();
    let title: Element<'a, Message> = design::body(label).width(Length::Fill).into();
    let header: Element<'a, Message> = widget::row::with_children(vec![
        title,
        design::caption(figure.text).class(tone.text_class()).into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center)
    .into();
    let mut rows: Vec<Element<'a, Message>> = vec![
        header,
        crate::ui_controls::budget_bar(figure.fraction, tone.bar_tone()),
    ];
    if let Some(line) = reset_line(window, now) {
        rows.push(design::caption(line).into());
    }
    let content: Element<'a, Message> = widget::column::with_children(rows)
        .spacing(space::XS)
        .into();
    match account::claude_session_note(provider, window) {
        Some(note) => crate::interaction::tooltip(content, note),
        None => content,
    }
}

#[cfg(test)]
impl State {
    /// Registers a managed account under a fixture root, as a finished
    /// sign-in would, and returns its id.
    pub(super) fn add_managed_fixture(&mut self, provider: Provider, key: u128) -> AccountId {
        let homes = self
            .homes
            .get_or_insert_with(|| Homes::at("/cagents-fixture/accounts"))
            .clone();
        let key = uuid::Uuid::from_u128(key);
        let mut registry = self.registry.clone();
        registry
            .register(
                registry::Registered {
                    key,
                    provider,
                    linked_home: None,
                    label: None,
                    email: Some(format!("{key}@example.com")),
                    organization: None,
                    added_at: 0,
                },
                &[],
            )
            .expect("a fixture account is new");
        self.set_registry(registry);
        let id = Account::managed(provider, key, homes.path(provider, key)).id();
        if let Some(state) = self.account_mut(&id) {
            state.probe.initialize_presence(true);
        }
        id
    }

    /// Makes `account` the one the reader starts new work on.
    pub(super) fn set_default_fixture(&mut self, account: &Account) {
        let mut registry = self.registry.clone();
        registry.set_default(account);
        self.set_registry(registry);
    }

    /// Links an account that new work in `repository` starts on.
    pub(super) fn link_project_default_fixture(
        &mut self,
        provider: Provider,
        repository: &Path,
        home: &Path,
    ) -> AccountId {
        let key = uuid::Uuid::new_v4();
        let mut registry = self.registry.clone();
        registry
            .link(
                provider,
                key,
                home.to_path_buf(),
                None,
                self.homes.as_ref(),
                1,
            )
            .expect("a fixture account is new");
        let linked = Account::linked(provider, key, home.to_path_buf());
        registry.set_project_default(repository, &linked);
        self.set_registry(registry);
        linked.id()
    }

    /// Changes only the synthetic in-memory registry; never writes a Store.
    pub(super) fn set_fixture_label(&mut self, id: &AccountId, label: Option<&str>) {
        let account = self
            .account(id)
            .expect("registered fixture account")
            .account
            .clone();
        self.registry.set_label(&account, label.map(str::to_owned));
    }

    /// Gives account `id` a current reading of one session window with
    /// `used` of it used, or no reading at all.
    pub(super) fn set_session_usage_fixture(&mut self, id: &AccountId, used: Option<f32>) {
        let now = self.now_ms;
        let account = self.account_mut(id).expect("a fixture account");
        account.usage_for_test().present = true;
        account.usage_for_test().snapshot = used.map(|used| {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
            snapshot.detail = None;
            snapshot.windows = vec![UsageWindow {
                key: "session".into(),
                kind: account::WindowKind::Session,
                label: "Session".into(),
                used,
                resets_at: Some(unix_seconds(now) + 3_600),
                span_secs: Some(5 * 3_600),
                binding: false,
            }];
            snapshot.refresh_status(false, false);
            snapshot
        });
    }

    pub(super) fn snapshot_for_test(&self, id: &AccountId) -> Option<&UsageSnapshot> {
        self.account(id)?.probe.snapshot()
    }
}

#[cfg(test)]
impl Cagents {
    /// Answers the newest discovery as finding every home and CLI where the
    /// window already believed it was, which is what a Try again's
    /// rediscovery reports on an unchanged machine.
    pub(super) fn settle_discovery_for_test(&mut self) {
        let restored = self
            .account_ui
            .accounts
            .iter()
            .filter(|state| !state.account.is_brokered())
            .map(|state| Restored {
                id: state.id.clone(),
                present: state.usage().present,
                entry: None,
            })
            .collect();
        drop(self.update(Message::AccountUi(Action::Located {
            generation: self.account_ui.discovery_generation,
            owners: self.account_ui.discovery_owners(),
            restored,
            installed: self.account_ui.installed.clone(),
        })));
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod app_tests;
