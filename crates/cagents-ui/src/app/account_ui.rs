//! Accounts: the status bar's per-provider chips and the popover each one
//! opens, the Accounts pane's table, adding and removing accounts, and the
//! account a new conversation starts on.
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

/// Where to install a provider's CLI, for one that publishes it.
pub(super) fn install_url(provider: Provider) -> Option<&'static str> {
    match provider {
        Provider::Claude => Some("https://code.claude.com/docs/en/setup"),
        Provider::Codex => Some("https://developers.openai.com/codex/cli/"),
        Provider::Omp => Some("https://github.com/can1357/oh-my-pi"),
        Provider::Antigravity => Some("https://antigravity.google/"),
        // Meta distributes Muse only to its employees.
        Provider::Muse => None,
    }
}
#[cfg(test)]
use cagents_ui_accounts::probe::Request;
use cagents_ui_accounts::probe::{
    Admission, Completion, LoginWatch, ProbeOwner, Reply, Usage, reset_since, same_usage_login,
};

use crate::account::login::{login_arguments, sign_in_provider};
use crate::account::{
    self, Account, AccountHome, AccountId, Identity, LiveReport, UsageSnapshot, UsageSource,
    UsageStatus, UsageWindow,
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

mod address_display;
mod forecast;
pub(super) mod resets;
mod table;
use address_display::AddressDisplay;
#[cfg(test)]
pub(super) use table::tests as table_tests;
#[cfg(test)]
pub(super) use table::{forget_cancel_id, forget_confirm_id, forget_item_id};

use crate::control::{Refusal, RequestError};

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

/// How tall the popover's weekly chart is, axis labels included: compact,
/// beside the window rows it sits under.
const POPOVER_CHART_HEIGHT: f32 = 91.0;

/// Cap concurrent routing requests across this window's conversations.
static ROUTING_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

/// How often a visible, focused window re-reads the clock and asks the
/// schedule whether an account is due.
const TICK: Duration = Duration::from_secs(30);
/// How often a sign-in in progress is checked for its terminal having
/// ended. The check reads only this window's own state; the CLI is asked
/// who it signed in as once, when the terminal ends.
const LOGIN_TICK: Duration = Duration::from_secs(1);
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
const POPOVER_WIDTH: f32 = 320.0;

/// The width of an account popover's scrolling body.
pub(super) fn account_popover_width() -> f32 {
    crate::ui_controls::scrolling_width(POPOVER_WIDTH)
}

/// Below this window width a chip keeps its glyph and ring and drops its
/// words, so the bar never pushes against the window edge.
const COMPACT_WIDTH: f32 = design::OVERLAY_DOCK_BREAKPOINT;

pub(super) struct State {
    address_display: AddressDisplay,
    accounts: Vec<AccountState>,
    installed: BTreeMap<Provider, bool>,
    /// Whether `installed` was judged on this process's own `PATH` before the
    /// shell's was read, so that a CLI only the shell finds reads as absent.
    installed_provisional: bool,
    /// Local metadata reads are superseded independently of usage probes.
    discovery_generation: u64,
    /// Ordinary probes wait for the refocused window to read shared usage.
    focus_discovery_pending: bool,
    /// Explicit refresh intent survives coalesced discovery; the owner still
    /// has to match when the current metadata read completes.
    discovery_manual: BTreeMap<AccountId, u64>,
    registry: Registry,
    /// A successful authoritative result has admitted the registry's policy.
    /// The constructor's default is only a placeholder until then.
    registry_ready: bool,
    store: Option<Store>,
    homes: Option<Homes>,
    remote_system_homes: BTreeMap<Provider, PathBuf>,
    remote_cache_keys: BTreeMap<AccountId, String>,
    /// The clock as of the last event that read it. Views format against
    /// this rather than reading the clock themselves, so a frame is a pure
    /// function of the state and a test can state the time.
    now_ms: Millis,
    popover: Option<AccountId>,
    cache: Option<Cache>,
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
    pub(super) fn probe_owner(&self, id: &AccountId) -> Option<u64> {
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

    /// Marks what discovery found as waiting for the shell's `PATH`.
    #[cfg(test)]
    pub(in crate::app) fn set_provisional_for_test(&mut self) {
        self.installed_provisional = true;
    }

    #[cfg(test)]
    pub(super) fn pending_probe_for_test(&self, id: &AccountId) -> Option<Request> {
        self.account(id)?.probe.pending_for_test()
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
                missing_device_cli(provider, &device.name).into()
            }
            _ => self.provider_status(provider).into(),
        }
    }

    pub(super) fn provider_status(&self, provider: Provider) -> &'static str {
        match self.installed.get(&provider) {
            None => "Checking provider…",
            Some(false) => "CLI not found on PATH",
            Some(true)
                if self.of(provider).any(|account| {
                    account.usage().identity.is_some()
                        && !account
                            .usage()
                            .snapshot
                            .as_ref()
                            .is_some_and(|snapshot| snapshot.status == UsageStatus::NeedsLogin)
                }) =>
            {
                "Account available"
            }
            Some(true)
                if self
                    .of(provider)
                    .any(|account| account.usage().identity.is_some()) =>
            {
                "Sign in again"
            }
            Some(true) => "Installed · sign in to get started",
        }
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
            discovery_generation: 0,
            focus_discovery_pending: false,
            discovery_manual: BTreeMap::new(),
            registry,
            registry_ready: false,
            store,
            homes,
            remote_system_homes: BTreeMap::new(),
            remote_cache_keys: BTreeMap::new(),
            now_ms: now_ms(),
            popover: None,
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
            catalogs_unsaved: BTreeSet::new(),
            saving_live: false,
            omp: OmpRecord::default(),
            turned_off: BTreeSet::new(),
            forecasts: Arc::default(),
            forecasting: false,
            forecast_again: false,
        };
        state.sync_accounts();
        state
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

    /// What another row's message calls `account`: [`Self::display_name`],
    /// but with the address it is listed as alone where its records name
    /// two logins, which that row's own message explains, and the system
    /// account named as such, since other rows can carry its address too.
    fn referred_name(&self, account: &AccountState) -> String {
        let name = self.name(account, false);
        if account.account.is_system() && self.registry.label(&account.account).is_none() {
            let own = format!("{}'s own login", probe::cli_name(account.account.provider));
            if name == own {
                name
            } else {
                format!("{own} ({name})")
            }
        } else {
            name
        }
    }

    /// [`Self::display_name`], naming both logins a disputed login's
    /// records name when `both`.
    fn name(&self, account: &AccountState, both: bool) -> String {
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
            return email;
        }
        if let Some(hint) = linked_hint {
            return format!("{} · {hint}", account.name());
        }
        if account.account.is_system() {
            // Named for its CLI rather than as a "default", which another
            // account may be.
            format!("{}'s own login", probe::cli_name(account.account.provider))
        } else if let Some(number) = self.unnamed_number(account) {
            format!("{} account {number}", account.name())
        } else {
            format!("{} account", account.name())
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
            // Antigravity supplies no login address. Where two paths would
            // have the same label, include just enough of each path to tell
            // them apart in the picker and in Settings.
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
    /// Antigravity reports no address, so its accounts are otherwise alike
    /// until the reader names them.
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

    /// Where an account's login lives, under its name in the switcher, when
    /// that tells it apart: a linked home, or a provider's own account. An
    /// account cagents manages is what the switcher lists, and the CLI's own
    /// login is named by its address like any other, as the pane names it,
    /// so saying where either lives adds nothing.
    fn account_origin(&self, account: &AccountState) -> Option<Cow<'static, str>> {
        if account.account.registry_key().is_none() && !account.account.is_brokered() {
            None
        } else if account.account.is_linked() {
            Some("Linked account".into())
        } else if account.account.is_brokered() {
            Some("Provider account".into())
        } else {
            None
        }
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

    /// Whether `provider` is in use, rather than turned off in the settings.
    pub(super) fn uses(&self, provider: Provider) -> bool {
        !self.turned_off.contains(&provider)
    }

    /// The providers turned off in the settings, in the order the app lists
    /// providers.
    pub(super) fn turned_off(&self) -> impl Iterator<Item = Provider> + '_ {
        Account::REPORTED
            .into_iter()
            .filter(|provider| self.turned_off.contains(provider))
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
            .is_some_and(|(provider, _)| !self.uses(*provider))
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
        Some(StartsNewWork {
            account: self.new_work_account(provider, now).id(),
            automatic: self.registry.automatic(provider),
        })
    }

    /// The account `provider` starts new work on outside a project at
    /// `now`: the default, or while cagents chooses, the account it has
    /// moved to once the default ran out.
    fn new_work_account(&self, provider: Provider, now: Millis) -> Account {
        let preferred = self.registry.default_account(provider, self.homes.as_ref());
        let preferred = self
            .account(&preferred.id())
            .map_or(preferred.clone(), |state| state.account.clone());
        if self.registry.automatic(provider) {
            self.automatic_alternate(&preferred, now)
                .unwrap_or(preferred)
        } else {
            preferred
        }
    }

    /// The account automatic switching moves to from `current` at `now`,
    /// once `current` reports exhaustion. Alternatives need current
    /// successful quota evidence and a nonconflicting identity.
    fn automatic_alternate(&self, current: &Account, now: Millis) -> Option<Account> {
        self.routing_blocked(current, now)
            .then(|| self.available_alternate(current, now))
            .flatten()
    }

    fn routing_blocked(&self, current: &Account, now: Millis) -> bool {
        self.account(&current.id())
            .filter(|source| !source.probe.usage_superseded(now))
            .and_then(|source| source.probe.snapshot())
            .is_some_and(|snapshot| account::routing::needs_alternate_for(current, snapshot, now))
    }

    fn alternate_accounts<'a>(
        &'a self,
        current: &Account,
    ) -> impl Iterator<Item = &'a AccountState> {
        let source = current.id();
        self.of(current.provider).filter(move |candidate| {
            candidate.id != source && !candidate.account.is_brokered() && self.listed(candidate)
        })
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

    fn available_alternate(&self, current: &Account, now: Millis) -> Option<Account> {
        self.alternate_accounts(current)
            .filter(|candidate| self.usage_available_for_routing(candidate, now))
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

    /// Whether the last discovery found no CLI for `provider` where this
    /// window's conversations run: on its device, for a device window.
    /// Unknown until discovery answers on the shell's `PATH`, which is not
    /// absence.
    pub(super) fn cli_missing(&self, provider: Provider) -> bool {
        !self.installed_provisional && self.cli_installed(provider) == Some(false)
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
        CatalogObservation::record(&mut self.catalogs, provider, catalog.into(), now)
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
                        identity: state.usage().identity.clone(),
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
                format!("This is the same provider home as {with}, so both rows are one login.")
            }
            Self::SameLogin { with } => format!(
                "Signed in to the same login as {with}. Both draw on one allowance. Use Archive duplicate in the extra home's menu to keep its files, or sign it in to another login."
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

/// A provider's status bar chip, which opens its usage popover.
pub(super) fn chip_id(provider: Provider) -> widget::Id {
    widget::Id::new(format!("account.chip.{provider:?}"))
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
    reset: resets::State,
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
                self.usage()
                    .identity
                    .as_ref()
                    .and_then(|identity| identity.email.as_deref())
            })
    }

    /// The window every summary of this account leads with as of `now`,
    /// while its figures are figures rather than a state: see
    /// [`lead_window`].
    fn headline(&self, now: Millis) -> Option<&UsageWindow> {
        let snapshot = self.usage().snapshot.as_ref()?;
        matches!(
            snapshot.status,
            UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
        )
        .then(|| lead_window(snapshot, now))
        .flatten()
    }

    /// Whether, as of `now`, every window of this account's figures has
    /// reset since they were read, which leaves no window to lead with.
    fn refilled(&self, now: Millis) -> bool {
        self.usage().snapshot.as_ref().is_some_and(|snapshot| {
            matches!(
                snapshot.status,
                UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
            ) && summary_status(snapshot, now) != UsageStatus::Limited
                && all_refilled(snapshot, now)
        })
    }

    /// Urgency follows consumed allowance, independent of the display mode.
    /// Old figures and failed checks must not look like current warnings.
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
                // The provider's warning is about one window: the one it
                // marked, else the one the account leads with. Every other
                // window speaks for itself by its own figure, so a week with
                // 80% left is not running low because the session is. A
                // warning another window's own figure already explains, such
                // as a model's allowance, is that window's, not the lead's.
                let status = summary_status(snapshot, now);
                let warned = snapshot
                    .windows
                    .iter()
                    .find(|warned| warned.binding && warned.kind != account::WindowKind::Scoped)
                    .or_else(|| lead_window(snapshot, now));
                // A window the provider marked keeps its warning; otherwise
                // another current window over the line explains it.
                let explained_elsewhere = !warned.is_some_and(|warned| warned.binding)
                    && snapshot.windows.iter().any(|other| {
                        other != window
                            && other.used > design::BUDGET_WARNING
                            && !snapshot.window_has_reset(other, now)
                    });
                let status = if status == UsageStatus::Warning
                    && (window.kind == account::WindowKind::Scoped
                        || warned.is_none_or(|warned| warned != window)
                        || explained_elsewhere)
                {
                    UsageStatus::Ok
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
/// the question is left for the next start.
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

    fn account(&self) -> Account {
        Account::managed(self.provider, self.key, self.home.clone())
    }
}

pub use crate::account::remote::Settled;

/// What the startup load found.
#[derive(Debug, Clone)]
pub struct Loaded {
    generation: u64,
    registry: Result<Registry, String>,
    restored: Vec<Restored>,
    catalogs: BTreeMap<Provider, CatalogObservation>,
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
    Install(Provider),
    Tick,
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
    /// Opens the popover for an account, or closes it with `None` or by
    /// naming the account whose popover is already open.
    Popover(Option<AccountId>),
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
    /// Shows an account and, when Cagents owns the choice, makes it default.
    ShowAccount(AccountId),
    OpenPane,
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
    RegistryLoaded(Result<Registry, String>),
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
    LinkStart(Provider),
    /// Opens the Accounts link form with the home of a saved conversation.
    RelinkAntigravityHome(String),
    LinkInput(String),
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
        result: Result<(uuid::Uuid, PathBuf, PathBuf, Option<std::ffi::OsString>), String>,
    },
    LoginTick,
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
        outcome: Outcome,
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
    ArchiveDuplicate(AccountId),
    /// A removal finished: the registry as it now stands and what was left
    /// behind, or why it was not removed.
    Removed {
        id: AccountId,
        result: Result<Box<(Registry, Option<String>)>, RequestError>,
    },
    /// Opens a row's menu, or closes it with `None`.
    Menu(Option<AccountId>),
    AddMenu(bool),
    OwnCodexConfig(bool),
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
    /// Whether this is the reader acting on the account surfaces, which a
    /// dialog in front of them must stop. Closing a popup never is.
    /// Whether the action is one a chip's popover sends, which goes on
    /// while it holds the keyboard as the chrome popup open.
    pub(super) fn sent_by_popover(&self) -> bool {
        matches!(
            self,
            Self::Popover(_)
                | Self::Escape(_)
                | Self::Dismiss(_)
                | Self::ShowAccount(_)
                | Self::OpenPane
                | Self::Refresh(_)
                | Self::Install(_)
                | Self::SignIn(_)
                | Self::SignInWithCode(_)
                | Self::CancelLogin(_)
                | Self::UseReportedLogin { .. }
                | Self::ResetStart(..)
                | Self::ResetConfirm(_)
                | Self::ResetCancel(_)
                | Self::ResetRecover(..)
                | Self::PreviewRow { .. }
        )
    }

    pub(super) fn blocked_while_modal(&self) -> bool {
        matches!(
            self,
            Self::ResetStart(_, _, _, _)
                | Self::ResetConfirm(_)
                | Self::ResetRecover(_, _)
                | Self::Refresh(_)
                | Self::Install(_)
                | Self::Popover(Some(_))
                | Self::ShowAccount(_)
                | Self::OpenPane
                | Self::UseReportedLogin { .. }
                | Self::SignIn(_)
                | Self::SignInWithCode(_)
                | Self::Add { .. }
                | Self::UseCodeForBlockedLogin(_)
                | Self::LinkStart(_)
                | Self::RelinkAntigravityHome(_)
                | Self::LinkCommit
                | Self::CancelLogin(_)
                | Self::SetDefault(_)
                | Self::SetAutomatic(_)
                | Self::SetProjectDefault(_, _)
                | Self::ClearProjectDefault(_, _)
                | Self::Rename(_)
                | Self::RenameCommit
                | Self::Remove(_)
                | Self::RemoveConfirm(_)
                | Self::ArchiveDuplicate(_)
                | Self::Menu(Some(_))
                | Self::AddMenu(true)
                | Self::OwnCodexConfig(_)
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

/// One account usage figure: its label and gauge always describe the same
/// whole percentage, regardless of which display mode the reader chose.
#[derive(Debug, Clone, PartialEq)]
struct UsageFigure {
    text: String,
    fraction: f32,
}

fn usage_figure(used: f32, mode: AccountUsageDisplay) -> UsageFigure {
    // Round toward caution: 42.4% used is shown as 43% used or 57% left.
    // Float noise must not turn an exact 43% into 44% used. Providers can
    // report over-cap consumption; only the remaining amount is capped.
    // Gauge geometry already saturates at full for fractions above one.
    let used = (used * 100.0 - 0.001).ceil().max(0.0);
    let (percent, suffix) = match mode {
        AccountUsageDisplay::Left => ((100.0 - used).clamp(0.0, 100.0) as u32, "left"),
        AccountUsageDisplay::Used => (used as u32, "used"),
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
    /// how full the window the chip leads with is. Healthy accounts keep the
    /// accent every gauge shares, so only an account in trouble stands out
    /// along the bar.
    fn of_usage(status: UsageStatus, used: f32) -> Self {
        if status == UsageStatus::Limited || used > design::BUDGET_CRITICAL {
            Self::Exhausted
        } else if status == UsageStatus::Warning || used > design::BUDGET_WARNING {
            Self::Low
        } else {
            Self::Current
        }
    }

    /// The color the chip's gauge takes, or `None` for the gauges' accent.
    pub(super) fn color(self) -> Option<fn(&cosmic::Theme) -> cosmic::iced::Color> {
        match self {
            Self::Low | Self::Attention => Some(design::warning_color),
            Self::Exhausted => Some(design::destructive_color),
            Self::Current | Self::Stale => None,
        }
    }

    /// The tone of the chip's ring: muted when stale, so an out-of-date
    /// figure never takes the accent of a live one, even where the ring is
    /// shown without the chip's text.
    pub(super) fn ring_tone(self) -> Option<design::Tone> {
        match self {
            Self::Stale => Some(design::Tone::Themed(design::muted_color)),
            tone => tone.color().map(design::Tone::Themed),
        }
    }

    /// The figure beside the chip's gauge. The gauge carries the tone; the
    /// figure stays in ordinary ink, because a low allowance said twice, in a
    /// coloured ring and coloured words, shouted where a glance is enough.
    pub(super) fn text_class(self) -> cosmic::theme::Text {
        match self {
            Self::Current | Self::Low | Self::Attention | Self::Exhausted => {
                cosmic::theme::Text::Default
            }
            // A caption's own muted ink.
            Self::Stale => cosmic::theme::Text::Custom(design::muted_text),
        }
    }

    /// Detailed bars retain their accent while current and healthy.
    fn bar_tone(self) -> design::Tone {
        design::Tone::Themed(match self {
            Self::Current => design::accent_color,
            Self::Stale => design::muted_color,
            Self::Low | Self::Attention => design::warning_color,
            Self::Exhausted => design::destructive_color,
        })
    }
}

/// What an account's chip says.
#[derive(Debug, Clone, PartialEq)]
struct Chip {
    text: String,
    /// The displayed usage fraction of the binding window, drawn as the ring.
    usage_fraction: Option<f32>,
    tone: ChipTone,
    /// Kept when the bar is too narrow for the rest of the text.
    essential: bool,
    /// The account's name and its figures, or one sentence when it has none.
    tooltip: RichTip<'static>,
}

/// The window every summary of an account leads with as of `now` - the chat
/// footer's ring, the status bar's chip, each row of the account pickers -
/// so that one account never shows two figures at once: the account-wide
/// window with the least left.
///
/// Providers can omit the binding mark even at 99% of a week used. One
/// model's own allowance leads only where the account has
/// nothing else, as Antigravity's pools are, since running out of it leaves
/// every other model working. A window whose reset time has passed since its
/// figure was read has been refilled, so its old figure does not lead; with
/// every window refilled, none does.
fn lead_window(snapshot: &UsageSnapshot, now: Millis) -> Option<&UsageWindow> {
    account::tightest(
        leading_windows(snapshot).filter(|window| !snapshot.window_has_reset(window, now)),
    )
}

/// The windows that can lead a summary of `snapshot`: the account-wide ones,
/// or, for an account with nothing else, its models' own allowances.
fn leading_windows(snapshot: &UsageSnapshot) -> impl Iterator<Item = &UsageWindow> {
    let account_wide = snapshot
        .windows
        .iter()
        .any(|window| window.kind != account::WindowKind::Scoped);
    snapshot
        .windows
        .iter()
        .filter(move |window| !account_wide || window.kind != account::WindowKind::Scoped)
}

/// Whether every window that could lead `snapshot` has reset since it was
/// read, as of `now`: refilled, though only the next check can give the
/// figures. One model's allowance still running does not hold the account.
fn all_refilled(snapshot: &UsageSnapshot, now: Millis) -> bool {
    let mut leading = leading_windows(snapshot).peekable();
    leading.peek().is_some() && leading.all(|window| snapshot.window_has_reset(window, now))
}

/// Once an account window refills, the remaining figures determine urgency.
/// Keep an explicit denial unless an exhausted account-wide window refilled.
fn summary_status(snapshot: &UsageSnapshot, now: Millis) -> UsageStatus {
    if matches!(
        snapshot.status,
        UsageStatus::NeedsLogin | UsageStatus::Unavailable
    ) {
        return snapshot.status;
    }
    if snapshot.ordinary_usage_allowed == Some(false) {
        return if snapshot.account_limit_has_reset(now) {
            UsageStatus::Ok
        } else {
            UsageStatus::Limited
        };
    }
    if leading_windows(snapshot).any(|window| snapshot.window_has_reset(window, now)) {
        UsageStatus::Ok
    } else {
        snapshot.status
    }
}

fn report_limit(
    snapshot: &UsageSnapshot,
    status: UsageStatus,
    window: Option<&UsageWindow>,
) -> bool {
    status == UsageStatus::Limited
        && (snapshot.ordinary_usage_allowed == Some(false) || window.is_none())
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

/// The status-bar row `window` is saved as: `window:` and its key, under the
/// name that outlasts the provider's renames of it.
fn preview_window_key(provider: Provider, window: &UsageWindow) -> String {
    let key = match provider {
        Provider::Claude => account::claude::stable_window_key(&window.key),
        Provider::Codex | Provider::Omp | Provider::Antigravity | Provider::Muse => &window.key,
    };
    format!("window:{key}")
}

fn preview_row_included(
    provider: Provider,
    snapshot: &UsageSnapshot,
    now: Millis,
    selected: Option<&Vec<String>>,
    key: &str,
) -> bool {
    selected.map_or_else(
        || {
            lead_window(snapshot, now)
                .is_some_and(|window| preview_window_key(provider, window) == key)
        },
        |rows| rows.iter().any(|row| row == key),
    )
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
        _ if key == "session" => "Session".into(),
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
        .windows
        .iter()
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
                mode,
            );
            if summary.usage_fraction.is_some() {
                if refilled {
                    summary = refilled_chip(account, name, mode);
                } else if multiple {
                    summary.text = usage_figure(window.used, mode).text;
                }
            }
            summary.text = format!("{}: {}", window.label, summary.text);
            summary
        })
        .collect();
    if selected.iter().any(|key| key == "credits")
        && let Some(credits) = &snapshot.credits
    {
        let text = format!("Extra: {}", credits.summary());
        chips.push(Chip {
            text: text.clone(),
            usage_fraction: None,
            tone: if is_stale(snapshot, now) {
                ChipTone::Stale
            } else {
                ChipTone::Current
            },
            essential: false,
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
            |snapshot| lead_window(snapshot, now),
            mode,
        );
        if let Some(window) = lead_window(snapshot, now) {
            summary.text = format!("{}: {}", window.label, summary.text);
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
        |snapshot| lead_window(snapshot, now),
        mode,
    );
    // An account-wide figure needs no name. One model's allowance leads only
    // where the account has nothing else, as Antigravity's pools are, and
    // then which models it is for is half of what it says.
    if summary.usage_fraction.is_some()
        && let Some(window) = account
            .headline(now)
            .filter(|window| window.kind == account::WindowKind::Scoped)
    {
        summary.text = format!("{}: {}", window.label, summary.text);
    }
    summary
}

/// An account as a row of an account picker sums it up: as its chip does,
/// though naming the window it leads with, since the rows of different
/// accounts may lead with different windows.
fn choice_chip(account: &AccountState, now: Millis, mode: AccountUsageDisplay) -> Chip {
    let mut summary = chip_with_window(
        account,
        account.name(),
        now,
        |snapshot| lead_window(snapshot, now),
        mode,
    );
    if summary.usage_fraction.is_some()
        && let Some(window) = account.headline(now)
    {
        summary.text = format!("{}: {}", window.label, summary.text);
    }
    summary
}

fn refilled_chip(account: &AccountState, name: &str, mode: AccountUsageDisplay) -> Chip {
    let mut tooltip = RichTip::new(name.to_owned()).note("Usage refilled since the last check");
    if let Some(failure) = &account.usage().failure {
        tooltip = tooltip.error(format!("Last check failed: {failure}"));
    }
    Chip {
        text: "Refilled".into(),
        usage_fraction: Some(usage_figure(0.0, mode).fraction),
        tone: ChipTone::Stale,
        essential: false,
        tooltip,
    }
}

fn chip_with_window(
    account: &AccountState,
    name: &str,
    now: Millis,
    window_of: impl Fn(&UsageSnapshot) -> Option<&UsageWindow>,
    mode: AccountUsageDisplay,
) -> Chip {
    let Some(snapshot) = &account.usage().snapshot else {
        return match &account.usage().failure {
            // Whether an ACP agent is signed in is not known, which its
            // popover offers to settle with Sign in.
            Some(failure) if account.account.provider.speaks_acp() => Chip {
                text: "Check failed".into(),
                usage_fraction: None,
                tone: ChipTone::Stale,
                essential: false,
                tooltip: RichTip::new(format!("cagents could not check {name}: {failure}")),
            },
            Some(failure) => Chip {
                text: "Unavailable".into(),
                usage_fraction: None,
                tone: ChipTone::Stale,
                essential: false,
                tooltip: RichTip::new(format!("{name} usage could not be read: {failure}")),
            },
            None => Chip {
                text: "Checking…".into(),
                usage_fraction: None,
                tone: ChipTone::Stale,
                essential: false,
                tooltip: RichTip::new(format!("Checking {name} usage…")),
            },
        };
    };
    let window = window_of(snapshot);
    let status = summary_status(snapshot, now);
    match snapshot.status {
        UsageStatus::NeedsLogin => Chip {
            text: "Sign in".into(),
            usage_fraction: None,
            tone: ChipTone::Attention,
            essential: true,
            tooltip: RichTip::new(format!("{name} is signed out. Sign in to see its usage.")),
        },
        UsageStatus::Unavailable => Chip {
            text: "Unavailable".into(),
            usage_fraction: None,
            tone: ChipTone::Stale,
            essential: false,
            tooltip: RichTip::new(
                snapshot
                    .detail
                    .clone()
                    .unwrap_or_else(|| format!("{name} reports no usage")),
            ),
        },
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
            if report_limit(snapshot, status, window) =>
        {
            Chip {
                // A provider that reports no limits is limited only by a
                // login with no allowance at all, not one that will reset.
                text: if account::reports_usage_limits(account.account.provider) {
                    "Limited"
                } else {
                    "No allowance"
                }
                .into(),
                usage_fraction: None,
                tone: if is_stale(snapshot, now) || account.usage().failure.is_some() {
                    ChipTone::Stale
                } else {
                    ChipTone::Attention
                },
                essential: true,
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
            if window.is_none() && all_refilled(snapshot, now) =>
        {
            refilled_chip(account, name, mode)
        }
        UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited => {
            let Some(window) = window else {
                if let Some(reason) = unread_limits(account.account.provider, snapshot) {
                    return Chip {
                        text: "Limits unavailable".into(),
                        usage_fraction: None,
                        tone: ChipTone::Stale,
                        essential: false,
                        tooltip: RichTip::new(name.to_owned()).note(reason),
                    };
                }
                return if account::reports_usage_limits(account.account.provider) {
                    Chip {
                        text: "No limits".into(),
                        usage_fraction: None,
                        tone: ChipTone::Current,
                        essential: false,
                        tooltip: RichTip::new(format!(
                            "{name} reports no usage limits for this account"
                        )),
                    }
                } else {
                    Chip {
                        text: "Limits not reported".into(),
                        usage_fraction: None,
                        tone: ChipTone::Current,
                        essential: false,
                        tooltip: RichTip::new(format!(
                            "{name} is signed in. It does not report its usage limits, so cagents cannot show them."
                        )),
                    }
                };
            };
            let stale = window_is_stale(snapshot, window, now);
            let figure = usage_figure(window.used, mode);
            let now_seconds = unix_seconds(now);
            let remaining = window
                .resets_at
                .filter(|reset| *reset > now_seconds)
                .map(|reset| account::format_remaining(reset - now_seconds));
            let as_of = stale
                .then(|| crate::ui_controls::recorded_ms(snapshot.window_observed_at(window)))
                .flatten()
                .map(|observed| {
                    format!(
                        "updated {}",
                        crate::ui_controls::Calendar::at_unix_ms(now)
                            .recent(observed)
                            .in_sentence()
                    )
                });
            let mut text = figure.text.clone();
            if let Some(when) = as_of.as_ref().or(remaining.as_ref()) {
                text.push_str(" · ");
                text.push_str(when);
            }
            let lead = window_row(window, mode, now_seconds);
            let mut tooltip =
                RichTip::new(name.to_owned()).row(if status == UsageStatus::Limited {
                    lead.warning()
                } else {
                    lead
                });
            if window.kind == account::WindowKind::Scoped {
                // Model allowances lead only where there is nothing
                // account-wide, so every other model's is listed with it:
                // the one with least left may not be the one in use.
                for other in snapshot
                    .windows
                    .iter()
                    .filter(|other| other.key != window.key)
                {
                    tooltip = tooltip.row(window_row_at(snapshot, other, now, mode));
                }
            } else if let Some(scoped) = snapshot
                .binding_window()
                .filter(|binding| binding.key != window.key)
            {
                // Keep the provider's binding window visible in the details.
                tooltip = tooltip.row(window_row_at(snapshot, scoped, now, mode));
            }
            if status == UsageStatus::Limited {
                tooltip = tooltip.warning("Limited until it resets.");
            }
            if let Some(as_of) = as_of.as_ref() {
                tooltip = tooltip.note(format!("Figures {as_of}"));
            }
            // The row greys these figures once a check fails; the status bar
            // says the same rather than presenting them as current.
            if let Some(failure) = &account.usage().failure {
                tooltip = tooltip.error(format!("Last check failed: {failure}"));
            }
            let tone = account.usage_tone(window, now);
            Chip {
                text,
                usage_fraction: Some(figure.fraction),
                tone,
                // An account that cannot take new work keeps its figure even
                // in a bar too narrow for the others'.
                essential: tone == ChipTone::Exhausted,
                tooltip,
            }
        }
    }
}

/// A usage window as a tooltip row: its figure, and when it resets. A reset
/// within the day reads as a countdown; a later one, as the day it falls on,
/// since the status bar already counts it down. An allowance run out reads
/// as a warning.
fn window_row(
    window: &UsageWindow,
    mode: AccountUsageDisplay,
    now_seconds: i64,
) -> TipRow<'static> {
    let row = TipRow::new(window.label.clone(), usage_figure(window.used, mode).text).detail_maybe(
        window.resets_at.filter(|at| *at > now_seconds).map(|at| {
            if at - now_seconds < 86_400 {
                format!("resets in {}", account::format_remaining(at - now_seconds))
            } else {
                format!("resets {}", account::format_local_moment(at, now_seconds))
            }
        }),
    );
    if window.used >= 1.0 {
        row.warning()
    } else {
        row
    }
}

fn window_row_at(
    snapshot: &UsageSnapshot,
    window: &UsageWindow,
    now: Millis,
    mode: AccountUsageDisplay,
) -> TipRow<'static> {
    if snapshot.window_has_reset(window, now) {
        TipRow::new(window.label.clone(), "Refilled").detail("since the last check")
    } else {
        window_row(window, mode, unix_seconds(now))
    }
}

/// The account new work starts on, for its tag in the pane and switcher.
pub(super) struct StartsNewWork {
    account: AccountId,
    /// Whether cagents chooses it, and moves on once it runs out, rather
    /// than the reader having set it as the default.
    automatic: bool,
}

impl StartsNewWork {
    /// `id`'s tag and what it means, if new work starts on it.
    pub(super) fn tag(&self, id: &AccountId) -> Option<(&'static str, &'static str)> {
        (&self.account == id).then_some(if self.automatic {
            (
                "Used for new chats",
                "New conversations start on this account until it runs out; then cagents picks another. Set an account as the default to stay on it.",
            )
        } else {
            ("Default", "New conversations start on this account.")
        })
    }

    /// `id`'s tag on a row whose check already marks it as where new work
    /// starts: nothing for a default the reader set, which the check says,
    /// but that cagents chooses, which it does not.
    pub(super) fn checked_tag(&self, id: &AccountId) -> Option<(&'static str, &'static str)> {
        self.automatic
            .then(|| self.tag(id))
            .flatten()
            .map(|(_, why)| ("Automatic", why))
    }
}

/// What a conversation's footer shows of the account it runs on: the
/// allowance the account has least of, as a ring in place of an avatar, and
/// every window and limit reset behind it in words.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct AccountGauge {
    /// The ring's fill, as the usage display setting states the window:
    /// what is left, or what is used.
    pub fraction: f32,
    pub tone: ChipTone,
    /// The ring's window and figure, such as `Weekly: 4% left`, for a
    /// reader who hears the ring rather than sees it.
    pub label: String,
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
/// [`lead_window`]); the rest are listed beneath it. A window whose reset
/// time has passed since its figure was read is listed as refilled.
fn account_gauge(
    account: &AccountState,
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
    let now_seconds = unix_seconds(now);
    let lead = lead_window(snapshot, now);
    // As the status bar's chip reads it: a provider that says ordinary use is
    // not allowed, or a limit with no window to show, is limited whatever
    // the figures say. A window that could lead and has refilled since then
    // may have lifted either.
    let limited = report_limit(snapshot, summary_status(snapshot, now), lead);
    let old = lead.map_or_else(
        || usage_is_old(snapshot, now),
        |window| window_is_stale(snapshot, window, now),
    );
    // Every window refilled since the check leaves no current figure: they
    // are as good as unused, but only the next check can say so.
    let stale = old || account.usage().failure.is_some() || (lead.is_none() && !limited);
    if lead.is_none() && !limited && !all_refilled(snapshot, now) {
        return None;
    }
    let tone = if stale {
        ChipTone::Stale
    } else if limited {
        ChipTone::Exhausted
    } else {
        lead.map_or(ChipTone::Stale, |window| account.usage_tone(window, now))
    };
    // The ring's own window leads, then the rest as the provider lists them.
    let mut rows: Vec<_> = lead
        .into_iter()
        .chain(
            snapshot
                .windows
                .iter()
                .filter(|window| !lead.is_some_and(|lead| std::ptr::eq(*window, lead))),
        )
        .map(|window| window_row_at(snapshot, window, now, mode))
        .collect();
    // Each kind of reset is a row of its own: what it clears, how many, and
    // when the first expires and whether it can be spent.
    rows.extend(
        account::resets::inventory_groups(&snapshot.resets, now_seconds)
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
                let expiry = account::resets::inventory_expiry(&group, now_seconds);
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
            TipTone::Warning,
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
    let (fraction, mut label) = match lead {
        Some(lead) => {
            let figure = usage_figure(lead.used, mode);
            (
                figure.fraction,
                format!("{} usage: {}", lead.label, figure.text),
            )
        }
        // A limit with no figure reads as an empty allowance.
        None if limited => (usage_figure(1.0, mode).fraction, "Limited".to_owned()),
        // Refilled windows read as full ones until the next check.
        None => (
            usage_figure(0.0, mode).fraction,
            "Usage refilled since last checked".to_owned(),
        ),
    };
    if limited && lead.is_some() {
        label = format!("Limited, {label}");
    }
    if stale && lead.is_some() {
        label.push_str(", not current");
    }
    Some(AccountGauge {
        fraction,
        tone,
        label,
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
fn signed_in(session: &TerminalSession) -> bool {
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
}

/// One provider's accounts as a conversation's account picker offers them,
/// with the homes that tell which of them a conversation runs on.
struct ProviderChoices {
    provider: Provider,
    /// Every account of the provider in list order, archived ones too,
    /// which a conversation can still be running on.
    accounts: Vec<Choice>,
    /// The first account at each home.
    by_home: BTreeMap<PathBuf, usize>,
    system: Option<usize>,
    /// Whether the system account exports a home of its own (see
    /// [`Account::launch_home`]).
    system_exports_home: bool,
    /// How many listed accounts are present.
    present: usize,
}

#[derive(Debug)]
struct Choice {
    id: AccountId,
    label: String,
    detail: String,
    usage_fraction: Option<f32>,
    tone: ChipTone,
    /// What a conversation running on the account shows of it.
    gauge: Option<AccountGauge>,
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
            let mut detail = Vec::new();
            if let Some(plan) = account.plan() {
                detail.push(plan);
            }
            let window = account.headline(state.now_ms);
            let limited = account.usage().snapshot.as_ref().is_some_and(|snapshot| {
                report_limit(snapshot, summary_status(snapshot, state.now_ms), window)
            });
            // Windows that have all refilled read as unused, as the chip and
            // the ring read them, until the next check gives their figures.
            let refilled = window.is_none() && account.refilled(state.now_ms);
            let usage = window
                .map(|window| usage_figure(window.used, display))
                .or_else(|| refilled.then(|| usage_figure(0.0, display)));
            let tone = window.map_or(ChipTone::Stale, |window| {
                account.usage_tone(window, state.now_ms)
            });
            match (&account.usage().snapshot, window.zip(usage.as_ref())) {
                _ if limited => detail.push("Limited".into()),
                // Rows of different accounts may lead with different
                // windows, so each names its own.
                (_, Some((window, figure))) => {
                    detail.push(format!("{}: {}", window.label, figure.text))
                }
                _ if refilled => detail.push("Refilled".into()),
                (Some(snapshot), None) if snapshot.status == UsageStatus::NeedsLogin => {
                    detail.push("Signed out".into())
                }
                _ => {}
            }
            choices.accounts.push(Choice {
                id: account.id.clone(),
                label: state.display_name(account),
                detail: detail.join(" · "),
                usage_fraction: usage.filter(|_| !limited).map(|figure| figure.fraction),
                tone,
                gauge: account_gauge(account, state.now_ms, display),
                listed,
                present: account.usage().present,
                system,
                conflict_free: state.login_conflict(account).is_none(),
            });
        }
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
    pub selected: bool,
    /// The displayed usage fraction of the leading window, for its ring.
    pub usage_fraction: Option<f32>,
    pub tone: ChipTone,
}

/// The accounts a conversation's composer offers: its provider's present
/// accounts, and the one it runs on whether or not that is.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct AccountChoices<'a> {
    accounts: &'a [Choice],
    current: Option<usize>,
}

impl<'a> AccountChoices<'a> {
    pub(super) fn iter(self) -> AccountChoicesIter<'a> {
        AccountChoicesIter {
            accounts: self.accounts.iter().enumerate(),
            current: self.current,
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
    accounts: std::iter::Enumerate<std::slice::Iter<'a, Choice>>,
    current: Option<usize>,
}

impl<'a> Iterator for AccountChoicesIter<'a> {
    type Item = ChatAccount<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let current = self.current;
        self.accounts
            .find(|(index, choice)| choice.listed && (choice.present || current == Some(*index)))
            .map(|(index, choice)| ChatAccount {
                id: &choice.id,
                label: &choice.label,
                detail: &choice.detail,
                selected: current == Some(index),
                usage_fraction: choice.usage_fraction,
                tone: choice.tone,
            })
    }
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
}

impl Cagents {
    pub(super) fn resume_catalog_accounts(&self) -> Vec<Account> {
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
    /// The models, and their efforts, a new conversation's composer offers.
    pub(super) fn automation_models(&self) -> crate::automation_ui::Models {
        // Every provider's, even one turned off: an automation saved on it
        // keeps its listed model and efforts. The editor offers the providers.
        Provider::ALL
            .into_iter()
            .filter_map(|provider| {
                let catalog = self.account_ui.catalog(provider)?;
                Some((provider, catalog.models.clone()))
            })
            .collect()
    }

    fn automation_account_entries(
        &self,
        archived: bool,
    ) -> Vec<crate::automation_ui::AccountChoice> {
        self.account_ui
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
            })
            .collect()
    }

    pub(super) fn automation_archived_account_choices(
        &self,
    ) -> Vec<crate::automation_ui::AccountChoice> {
        self.automation_account_entries(true)
    }

    pub(super) fn automation_account_choices(&self) -> Vec<crate::automation_ui::AccountChoice> {
        let mut choices = self.automation_account_entries(false);
        let omp = Account::system(Provider::Omp);
        if !choices.iter().any(|choice| choice.id == omp.id()) {
            choices.push(crate::automation_ui::AccountChoice {
                label: "Omp (provider-managed login)".into(),
                provider: Provider::Omp,
                id: omp.id(),
            });
        }
        choices
    }

    /// The usage surfaces and the existing background policy for providers
    /// that can switch accounts between turns. An Accounts pane behind
    /// another tab is not one: it catches up when it comes back into view.
    fn accounts_surface_visible(&self) -> bool {
        self.settings.show_status_bar
            || self.accounts_pane_on_screen()
            || [Provider::Claude, Provider::Codex]
                .into_iter()
                .any(|provider| self.account_ui.registry.automatic(provider))
    }

    /// Whether the Accounts pane is open and on screen.
    pub(super) fn accounts_pane_on_screen(&self) -> bool {
        self.utility_card(&CardKind::Accounts)
            .is_some_and(|card| self.workspace.visibility(card) == Some(VisibilityClass::Visible))
    }

    /// The Accounts pane came into view in the focused window, by a change
    /// of tab, channel or workspace or a dialog closing. Figures older than a
    /// return to the window accepts are read now rather than at the next
    /// tick, after the accounts are found again, as on opening the pane.
    /// Fresh figures, from this window, another or a running conversation,
    /// are not read again, and when nothing would be read the accounts are
    /// not looked for either: going back and forth costs nothing.
    pub(super) fn accounts_pane_shown_again(&mut self) -> Task<Message> {
        if self.account_ui.focus_discovery_pending {
            // The return to the window this came with already does both.
            return Task::none();
        }
        let now = now_ms();
        let focused = self.refresh_ui.focused;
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
            return Task::none();
        }
        Task::batch([self.locate_accounts(), self.refresh_forecasts()])
    }

    fn antigravity_probes_needed(&self) -> bool {
        let provider = Provider::Antigravity;
        if !self.account_ui.uses(provider) || self.account_ui.cli_installed(provider) == Some(false)
        {
            return false;
        }
        self.settings.show_status_bar
            || self
                .workspace
                .mounted_visibility()
                .any(|(card, visibility)| {
                    visibility == VisibilityClass::Visible
                        && match self.cards.get(&card) {
                            Some(CardRuntime::Accounts) => true,
                            Some(CardRuntime::Chat(runtime)) => {
                                runtime.session.launch.provider == provider
                                    && self.account_ui.registry.automatic(provider)
                            }
                            _ => false,
                        }
                })
    }

    /// Whether a chat on screen shows a gauge of the account it runs on.
    pub(super) fn footer_shows_account_usage(&self) -> bool {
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
    pub(super) fn account_subscription(&self) -> Subscription<Message> {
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
        Subscription::batch([usage, logins])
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
    pub(super) fn load_accounts(&mut self) -> Task<Message> {
        if crate::device::is_remote() {
            return self.load_device_accounts(crate::device_service::Operation::AccountsRead);
        }
        self.account_ui.discovery_generation = self.account_ui.discovery_generation.wrapping_add(1);
        let generation = self.account_ui.discovery_generation;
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
                // Not while the registry cannot be read, or its accounts' homes
                // cannot be found, which would take every added account for
                // one since removed.
                if let (Some(cache), Ok(_), Some(_)) = (&cache, &registry, &homes) {
                    let keep = accounts.iter().filter_map(Account::cache_key).collect();
                    if let Err(error) = cache.prune(&keep, now) {
                        tracing::debug!(%error, "the account usage cache could not be pruned");
                    }
                }
                Loaded {
                    generation,
                    registry,
                    restored,
                    catalogs,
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
    fn locate_accounts(&mut self) -> Task<Message> {
        self.locate_accounts_for(None)
    }

    fn locate_accounts_for(&mut self, manual: Option<(AccountId, u64)>) -> Task<Message> {
        // A device window learns which CLIs exist from its device's accounts
        // snapshot; this computer's PATH would describe the wrong machine.
        if let Some((id, owner)) = manual {
            self.account_ui.discovery_manual.insert(id, owner);
        }
        if crate::device::is_remote() {
            return self.load_device_accounts(crate::device_service::Operation::AccountsRefresh);
        }
        self.account_ui.discovery_generation = self.account_ui.discovery_generation.wrapping_add(1);
        let generation = self.account_ui.discovery_generation;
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

    fn load_device_accounts(
        &mut self,
        operation: crate::device_service::Operation,
    ) -> Task<Message> {
        self.account_ui.discovery_generation = self.account_ui.discovery_generation.wrapping_add(1);
        let generation = self.account_ui.discovery_generation;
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
    pub(super) fn reload_registry(&mut self) -> Task<Message> {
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
            Message::AccountUi(Action::RegistryLoaded(result))
        })
    }

    /// Applies `change` to the registry on the blocking pool and reports the
    /// result as [`Action::Saved`].
    fn save_registry(
        &mut self,
        origin: RegistrySaveOrigin,
        change: impl FnOnce(&mut Registry) + Send + 'static,
    ) -> Task<Message> {
        if crate::device::is_remote() {
            let expected_revision = self.account_ui.registry.revision();
            let mut registry = self.account_ui.registry.clone();
            change(&mut registry);
            return cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    let registry = serde_json::to_value(registry)
                        .map_err(|error| RequestError::Failed(error.to_string()))?;
                    match crate::device_service::request_unless_busy(
                        crate::device_service::Operation::AccountsUpdate {
                            expected_revision,
                            registry,
                        },
                    )? {
                        crate::device_service::Reply::AccountRegistry(value) => {
                            serde_json::from_value(value)
                                .map_err(|error| RequestError::Failed(error.to_string()))
                        }
                        _ => Err(RequestError::Failed(
                            "The device did not save account preferences".into(),
                        )),
                    }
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

    /// Computes the forecasts again on the blocking pool, while the pane or
    /// a popover shows them: the figures may have moved, the history file
    /// may have grown, and a reading ages into staleness by itself.
    fn refresh_forecasts(&mut self) -> Task<Message> {
        let shown =
            self.utility_card(&CardKind::Accounts).is_some() || self.account_ui.popover.is_some();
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
        let state = &self.account_ui;
        let inputs: Vec<forecast::Input> = state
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
            .collect();
        let previous = state.forecasts.clone();
        let range = state.table.range;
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
    pub(super) fn accounts_surface_changed(&mut self) -> Task<Message> {
        if !self.settings.show_status_bar {
            self.close_account_popover();
        }
        self.locate_accounts()
    }

    /// Called with the main window's focus changes, after `refresh_ui` has
    /// recorded them; `regained` is whether the window was unfocused before.
    pub(super) fn accounts_focus_changed(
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
        self.account_ui.focus_discovery_pending = true;
        let discovery = if crate::device::is_remote() {
            Task::none() // reload_registry already refreshes remote CLI presence.
        } else {
            self.locate_accounts()
        };
        Task::batch([self.reload_registry(), discovery])
    }

    /// Whether an account's menu asks whether to forget its home.
    pub(super) fn account_forget_asked(&self) -> bool {
        let table = &self.account_ui.table;
        table.confirm_remove.is_some() && table.menu == table.confirm_remove
    }

    /// The account asked whether to spend one of its usage resets.
    ///
    /// With `in_popover`, only one asked in the open account popover, which
    /// is in front of every pane; otherwise only one asked anywhere else.
    pub(super) fn usage_reset_asked(&self, in_popover: bool) -> Option<AccountId> {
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

    fn reset_in_popover(&self, surface: &str) -> bool {
        surface == "popover" && self.account_popover().is_some()
    }

    /// Whether a usage reset asked on `surface` is in front of the person:
    /// in the open account popover, or in the focused pane.
    fn reset_in_front(&self, surface: &str) -> bool {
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

    /// The account the open status bar popover shows: a chrome popup, open
    /// from its provider's chip.
    fn account_popover(&self) -> Option<&AccountState> {
        let Some(chrome_ui::Popup::Account(provider)) = self.chrome_ui.open_popup() else {
            return None;
        };
        self.account_ui
            .popover
            .as_ref()
            .and_then(|id| self.account_ui.account(id))
            .filter(|account| account.account.provider == provider)
    }

    /// Closes the status bar's account popover; whether it was open.
    fn close_account_popover(&mut self) -> bool {
        let open = self.account_popover().is_some();
        if let Some(popup @ chrome_ui::Popup::Account(_)) = self.chrome_ui.open_popup() {
            self.chrome_ui.close_popup(popup);
        }
        self.account_ui.popover = None;
        open
    }

    /// Keeps the account popover's chrome popup and the account it shows
    /// together, however either went: the popup closing, or another taking
    /// its place, forgets the account; the account going, or its provider
    /// being turned off, closes the popup.
    pub(super) fn reconcile_account_popover(&mut self) {
        let popup_open = matches!(
            self.chrome_ui.open_popup(),
            Some(chrome_ui::Popup::Account(_))
        );
        // As long as it has something to show: see `account_popover_content`.
        let shown = self
            .account_popover()
            .is_some_and(|account| self.chip_lead(account.account.provider).is_some());
        if (popup_open && !shown) || (!popup_open && self.account_ui.popover.is_some()) {
            self.close_account_popover();
        }
    }

    /// Escape in the open account popover or menu: withdraws the question
    /// it asks, else dismisses it back to `opener`.
    pub(super) fn escape_account_popup(&mut self, opener: widget::Id) -> Task<Message> {
        if self.account_popover().is_some() {
            if let Some(id) = self.usage_reset_asked(true) {
                return self.update_account_ui(Action::ResetCancel(id));
            }
        } else if self.account_forget_asked() {
            return self.update_account_ui(Action::RemoveCancel);
        }
        self.update_account_ui(Action::Dismiss(opener))
    }

    /// The account popups' share of a key event, like the chrome's popups:
    /// a dialog opening closes them, and Escape closes them before anything
    /// behind.
    /// The control the open account popover or menu returns the keyboard
    /// to, when one is open.
    fn account_escape_opener(&self) -> Option<widget::Id> {
        let state = &self.account_ui;
        if let Some(account) = self.account_popover() {
            return Some(chip_id(account.account.provider));
        }
        if state.table.add_menu {
            return Some(table::add_id());
        }
        if let Some(provider) = state.table.provider_menu {
            return Some(table::provider_menu_id(provider));
        }
        state.table.menu.as_ref().map(table::menu_id)
    }

    pub(super) fn account_key_event(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        if self.modal_is_open() {
            for state in &mut self.account_ui.accounts {
                state.reset.confirmation = None;
            }
        }
        if self.account_popover().is_none() && !self.account_ui.table.has_popup() {
            return None;
        }
        if self.modal_is_open() {
            self.close_account_popover();
            self.account_ui.table.close_popups();
            return None;
        }
        // The popover and menus answer Escape on their own surfaces; this
        // answers it while they are not drawn, and for a rename.
        is_escape_press(event).then(|| {
            if let Some(opener) = self.account_escape_opener() {
                return self.update_account_ui(Action::Dismiss(opener));
            }
            self.account_ui.table.escape();
            Task::none()
        })
    }

    fn probe_accounts(&mut self, trigger: Trigger) -> Task<Message> {
        self.probe_due_accounts(trigger, false)
    }

    fn probe_due_accounts(&mut self, trigger: Trigger, refocused: bool) -> Task<Message> {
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
    pub(super) fn refresh_routing_accounts(
        &mut self,
        current: &Account,
    ) -> (BTreeSet<AccountId>, Task<Message>) {
        let now = now_ms();
        let candidates: Vec<_> = self
            .account_ui
            .alternate_accounts(current)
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
    pub(super) fn account_limit_reported(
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
    fn reporting_account(&self, provider: Provider, recipe: &LaunchRecipe) -> Option<AccountId> {
        match provider {
            Provider::Claude | Provider::Codex | Provider::Antigravity => {
                self.chat_account(provider, recipe)
            }
            Provider::Muse => {
                let id = Account::system(provider).id();
                self.account_ui.account(&id).is_some().then_some(id)
            }
            Provider::Omp => None,
        }
    }

    /// Account discovery can bind a previously unknown launch home. Keep the
    /// occurrence on its runtime until that exact recipe resolves; never guess
    /// a default account for a rejection.
    pub(super) fn refresh_chat_limit_accounts(&mut self) -> Task<Message> {
        let requests = self
            .workspace
            .mounted_visibility()
            .filter(|(_, visibility)| *visibility == VisibilityClass::Visible)
            .filter_map(|(card, _)| {
                let CardRuntime::Chat(runtime) = self.cards.get(&card)? else {
                    return None;
                };
                (runtime.limit_refresh_pending
                    && runtime.is_visible()
                    && self
                        .reporting_account(
                            runtime.session.launch.provider,
                            &runtime.session.launch.recipe,
                        )
                        .is_some())
                .then(|| (card, runtime.session.launch.clone()))
            })
            .collect::<Vec<_>>();
        let mut tasks = Vec::new();
        for (card, launch) in requests {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                runtime.limit_refresh_pending = false;
            }
            tasks.push(self.account_limit_reported(launch.provider, &launch.recipe));
        }
        Task::batch(tasks)
    }

    fn arm_limit_wake(&mut self, id: &AccountId, now: Millis) -> Option<Task<Message>> {
        if !self.refresh_ui.focused || !self.account_ui.probe_policy_ready(id, Trigger::Limit, now)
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

    fn probe_account(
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
        let focused = self.refresh_ui.focused;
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
                    .unwrap_or_else(Outcome::Failed);
                Message::AccountUi(Action::ProbeFinished(request.answered(outcome, false)))
            }));
        }
        let account = request.account().clone();
        let force = request.force();
        let login_changed = request.refresh_profile();
        let invalidate_plan = login_changed
            .then(|| cache.clone().zip(account.cache_key()))
            .flatten();
        // Only the system Claude login can have a second record, and only
        // while it exports no home of its own (as the probe reads it).
        let settle = (request.record_finished_login()
            && account.provider == Provider::Claude
            && matches!(account.home, account::AccountHome::System)
            && account.launch_home().is_none())
        .then(|| cache.clone().zip(account.cache_key()))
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
                    let outcome = Outcome::Failed(format!(
                        "The signed-in account’s plan could not be refreshed: {error}"
                    ));
                    return Message::AccountUi(Action::ProbeFinished(
                        request.answered(outcome, false),
                    ));
                }
            }
            if let Some((cache, key)) = settle
                && !crate::device::is_remote()
            {
                let settled = tokio::task::spawn_blocking(move || {
                    let at = crate::chat::now_ms().ok_or_else(|| {
                        std::io::Error::other("The system clock is before the Unix epoch")
                    })?;
                    cache.settle(&key, Some(account::cache::Settled::SignedIn { at }))
                })
                .await;
                if let Ok(Err(error)) = settled {
                    tracing::debug!(%error, "cannot record the finished sign-in");
                }
            }
            let outcome = if crate::device::is_remote() {
                tokio::task::spawn_blocking(move || {
                    let operation = if login_changed {
                        crate::device_service::Operation::AccountProbeAfterLogin { account }
                    } else {
                        crate::device_service::Operation::AccountProbe { account, force }
                    };
                    match crate::device_service::request(operation)? {
                        crate::device_service::Reply::AccountProbe(value) => {
                            serde_json::from_value(value).map_err(|error| error.to_string())
                        }
                        _ => Err("The device did not return account usage".into()),
                    }
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
                .unwrap_or_else(Outcome::Failed)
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
    fn read_omp(&mut self, trigger: Trigger, now: Millis) -> Option<Task<Message>> {
        let focused = self.refresh_ui.focused;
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
    fn start_omp_read(&mut self) -> Option<Task<Message>> {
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
    pub(super) fn account_reported(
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

    /// Takes the models a running conversation listed and queues them for
    /// the cache like its figures.
    pub(super) fn observe_chat_catalog(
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
    pub(super) fn observe_listed_models(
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
    fn save_live(&mut self, id: AccountId) -> Task<Message> {
        if self.account_ui.cache.is_none() && !crate::device::is_remote() {
            return Task::none();
        }
        self.account_ui.live_unsaved.insert(id);
        self.schedule_live_save()
    }

    fn schedule_live_save(&mut self) -> Task<Message> {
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
    fn probe_queued(&mut self, provider: Provider) -> Task<Message> {
        self.drain_queued_probes(QueuedProbes::Provider(provider))
    }

    fn drain_queued_probes(&mut self, scope: QueuedProbes) -> Task<Message> {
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
    fn probe_after_discovery(&mut self) -> Task<Message> {
        let refocused = std::mem::take(&mut self.account_ui.focus_discovery_pending);
        let manual = std::mem::take(&mut self.account_ui.discovery_manual);
        if manual.is_empty() {
            let probe = self.probe_due_accounts(Trigger::Focus, refocused);
            return if refocused {
                Task::batch([probe, self.refresh_forecasts()])
            } else {
                probe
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
        ])
    }

    pub(super) fn update_account_ui(&mut self, action: Action) -> Task<Message> {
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
                    Task::batch([task, self.reload_registry()])
                }
                // Refused before the home was made, so pressing Add again
                // tries the same thing afresh.
                Err(RequestError::Refused(refusal)) => {
                    self.status = Some(TransientNotice::warning(format!(
                        "{}, so no {} account was added. Try again in a moment.",
                        refusal.cause(),
                        provider.label()
                    )));
                    Task::none()
                }
                Err(RequestError::Failed(error)) => {
                    self.status = Some(TransientNotice::error(error).answering_request());
                    Task::none()
                }
            },
            Action::RemoteLoaded(generation, result) => {
                if generation != self.account_ui.discovery_generation {
                    return Task::none();
                }
                let snapshot = match result {
                    Ok(snapshot) => *snapshot,
                    Err(error) => {
                        let requested = !self.account_ui.discovery_manual.is_empty();
                        self.account_ui.discovery_manual.clear();
                        self.account_ui.focus_discovery_pending = false;
                        self.status = Some(
                            TransientNotice::error(format!(
                                "The device accounts could not be read: {error}"
                            ))
                            .answering_request_if(requested),
                        );
                        return Task::none();
                    }
                };
                self.account_ui.homes = snapshot.homes;
                self.account_ui.remote_system_homes = snapshot.system_homes;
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
                self.update_account_ui(Action::Loaded(Box::new(Loaded {
                    generation,
                    registry: Ok(snapshot.registry),
                    restored,
                    installed: snapshot.installed,
                    catalogs: snapshot.catalogs,
                    provisional: false,
                })))
            }
            Action::RemoteLogin(id, owner, result) => {
                if !self.finish_login_preparation(&id, owner) {
                    return Task::none();
                }
                let recipe = match result {
                    Ok(recipe) => recipe,
                    Err(error) => {
                        self.status = Some(TransientNotice::error(error).answering_request());
                        return Task::none();
                    }
                };
                if self
                    .account_ui
                    .account(&id)
                    .is_some_and(|state| self.account_sign_in_running(&state.account))
                {
                    self.status = Some(TransientNotice::warning(
                        "This account is already signing in. Finish or close its sign-in terminal first.",
                    ));
                    return Task::none();
                }
                let now = now_ms();
                if let Some(state) = self.account_ui.account_mut(&id) {
                    state.begin_sign_in(now);
                }
                let (task, terminal) = self.open_login_terminal(recipe, "Sign in on device".into());
                if let Some(state) = self.account_ui.account_mut(&id) {
                    state.sign_in_terminal = Some(terminal);
                }
                task
            }
            Action::Tick => {
                let probe = self.probe_accounts(Trigger::Tick);
                Task::batch([probe, self.refresh_forecasts()])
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
                    self.account_ui.installed = loaded.installed;
                    self.account_ui.installed_provisional = loaded.provisional;
                }
                let owners_before = self.account_ui.discovery_owners();
                let was_ready = self.account_ui.registry_ready;
                let mut migration = Task::none();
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
                        self.recover_logins();
                    }
                    Err(error) if current_discovery => {
                        self.status = Some(TransientNotice::error(format!(
                            "Your added accounts could not be read: {error}"
                        )));
                    }
                    Err(_) => {}
                }
                if current_discovery {
                    self.account_ui.restore(loaded.restored);
                }
                for (provider, catalog) in loaded.catalogs {
                    self.account_ui.take_catalog(provider, catalog, now);
                }
                self.refresh_chat_drafts();
                let drafts = self.move_drafts_off_missing_providers();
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
                Task::batch([follow_up, migration, drafts, self.refresh_forecasts()])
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
                let drafts = self.move_drafts_off_missing_providers();
                Task::batch([self.probe_after_discovery(), drafts])
            }
            Action::ProbeFinished(reply) => {
                let probed = self.account_probed(reply);
                Task::batch([probed, self.refresh_forecasts()])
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
                Task::none()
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
                self.escape_answered = true;
                self.escape_account_popup(opener)
            }
            Action::Dismiss(opener) => {
                let open = self.close_account_popover()
                    | std::mem::take(&mut self.account_ui.table.add_menu)
                    | self.account_ui.table.menu.take().is_some()
                    | self.account_ui.table.provider_menu.take().is_some();
                self.account_ui.table.confirm_remove = None;
                if !open {
                    return Task::none();
                }
                crate::ui_controls::return_focus(opener).map(cosmic::Action::App)
            }
            Action::Popover(id) => {
                let shown = self.account_popover().map(|account| account.id.clone());
                let opening = id
                    .filter(|id| shown.as_ref() != Some(id))
                    .and_then(|id| Some((self.account_ui.account(&id)?.account.provider, id)));
                let Some((provider, id)) =
                    opening.filter(|_| self.settings.show_status_bar && !self.modal_is_open())
                else {
                    self.close_account_popover();
                    return Task::none();
                };
                self.account_ui.popover = Some(id.clone());
                let open = self.open_chrome_popup(chrome_ui::Popup::Account(provider));
                let now = now_ms();
                self.account_ui.now_ms = now;
                // Opening the popover is the reader looking at the figures.
                let probe = self
                    .probe_account(&id, Trigger::Focus, now)
                    .unwrap_or_else(Task::none);
                Task::batch([open, probe, self.refresh_forecasts()])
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
                let automatic = lead_window(snapshot, self.account_ui.now_ms)
                    .map(|window| preview_window_key(provider, window))
                    .into_iter()
                    .collect();
                let rows = self
                    .settings
                    .usage_preview_rows
                    .entry(account.account.provider.executable().to_owned())
                    .or_insert(automatic);
                rows.retain(|row| row != &key);
                if included {
                    rows.push(key);
                }
                self.save_settings_task(false)
            }
            Action::ShowAccount(id) => {
                let Some(account) = self
                    .account_ui
                    .account(&id)
                    .map(|state| state.account.clone())
                else {
                    return Task::none();
                };
                self.account_ui.popover = Some(id.clone());
                let now = now_ms();
                self.account_ui.now_ms = now;
                let probe = self
                    .probe_account(&id, Trigger::Focus, now)
                    .unwrap_or_else(Task::none);
                let conflict = self
                    .account_ui
                    .account(&id)
                    .and_then(|state| self.account_ui.login_conflict(state));
                let save = if account.is_brokered() || conflict.is_some() {
                    // Omp chooses its own account for new conversations.
                    Task::none()
                } else {
                    self.save_registry(RegistrySaveOrigin::Requested, move |registry| {
                        registry.set_default(&account)
                    })
                };
                Task::batch([probe, save])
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
                if !self.finish_login_preparation(&id, owner) {
                    return Task::none();
                }
                self.open_login_prepared(&id, provider, device, program)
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
                    self.account_ui.set_registry(registry);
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
                match result {
                    Ok(registry) => self.account_ui.set_registry(*registry),
                    // Refused before anything was saved: the accounts still
                    // show what the device has, and the same change can be
                    // made again.
                    Err(RequestError::Refused(refusal)) => {
                        self.status = Some(TransientNotice::warning(format!(
                            "{}, so the change to your accounts was not saved. Try again in a moment.",
                            refusal.cause()
                        )));
                    }
                    Err(RequestError::Failed(error)) => {
                        let notice = TransientNotice::error(format!(
                            "The change to your accounts could not be saved: {error}"
                        ));
                        self.status = Some(match origin {
                            RegistrySaveOrigin::Requested => notice.answering_request(),
                            RegistrySaveOrigin::Background => notice,
                        });
                    }
                }
                Task::none()
            }
            Action::Add { provider, device } => self.add_account(provider, device),
            Action::UseCodeForBlockedLogin(key) => self.use_code_for_blocked_login(key),
            Action::LinkStart(provider) => {
                self.account_ui.table.add_menu = false;
                self.account_ui.table.link = Some((provider, String::new()));
                widget::text_input::focus(table::link_id())
            }
            Action::RelinkAntigravityHome(path) => {
                if self.account_ui.table.linking {
                    return self.update_account_ui(Action::OpenPane);
                }
                self.account_ui.table.close_popups();
                self.account_ui.table.link = Some((Provider::Antigravity, path));
                // Set up the form first so opening Accounts focuses its input.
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
            Action::LinkInput(path) => {
                if !self.account_ui.table.linking
                    && let Some((_, draft)) = &mut self.account_ui.table.link
                {
                    *draft = path;
                }
                Task::none()
            }
            Action::LinkCommit => self.link_account_home(),
            Action::LinkCancel => {
                if !self.account_ui.table.linking {
                    self.account_ui.table.link = None;
                    // Giving up on the link is an answer to why it failed.
                    self.resolve_notice(NoticeKey::AccountLink);
                }
                Task::none()
            }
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
                            TransientNotice::success(if recovered {
                                "That account home is already listed."
                            } else {
                                "Existing account home added."
                            })
                            .with_key(NoticeKey::AccountLink),
                        );
                        let id = self
                            .account_ui
                            .accounts
                            .iter()
                            .find(|state| state.account.registry_key() == Some(key))
                            .map(|state| state.id.clone());
                        id.and_then(|id| self.probe_account(&id, Trigger::Manual, now_ms()))
                            .unwrap_or_else(Task::none)
                    }
                    // Refused before anything was read or added; the form
                    // stays open to add it again.
                    Err(RequestError::Refused(refusal)) => {
                        self.status = Some(
                            TransientNotice::warning(format!(
                                "{}, so the account home was not added. Try again in a moment.",
                                refusal.cause()
                            ))
                            .with_key(NoticeKey::AccountLink),
                        );
                        Task::none()
                    }
                    Err(RequestError::Failed(error)) => {
                        self.status = Some(
                            TransientNotice::error("Could not use that account home.")
                                .with_details(self.account_ui.address_display.text(&error))
                                .with_key(NoticeKey::AccountLink)
                                .answering_request(),
                        );
                        Task::none()
                    }
                }
            }
            Action::HomeReady {
                provider,
                device,
                recovery,
                result,
            } => self.open_account_login(provider, device, recovery, result),
            Action::LoginTick => self.check_logins(),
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
                if let Some(login) = self
                    .account_ui
                    .logins
                    .iter_mut()
                    .find(|login| login.key == key)
                    && login.phase == LoginPhase::Verifying
                {
                    login.phase = LoginPhase::CallbackBlocked;
                }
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
                        tracing::debug!(%error, "the daemon could not say which sign-ins ended");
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
                        self.status = Some(
                            TransientNotice::error(format!(
                                "The sign-in could not be stopped: {error}"
                            ))
                            .answering_request_if(requested),
                        );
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
                if phase != LoginPhase::Waiting {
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
                let Some(account) = self
                    .account_ui
                    .account(&id)
                    .filter(|state| self.account_ui.login_conflict(state).is_none())
                    .map(|state| state.account.clone())
                else {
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
                let Some(account) = self
                    .account_ui
                    .account(&id)
                    .filter(|state| self.account_ui.login_conflict(state).is_none())
                    .map(|state| state.account.clone())
                else {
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
            Action::Install(provider) => match install_url(provider) {
                Some(link) => {
                    self.open_clicked_link(url::Url::parse(link).expect("fixed install URL"))
                }
                None => Task::none(),
            },
            Action::RenameCommit => {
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
                self.save_registry(RegistrySaveOrigin::Requested, move |registry| {
                    registry.set_label(&account, Some(draft))
                })
            }
            Action::RenameCancel => {
                self.account_ui.table.rename = None;
                Task::none()
            }
            Action::Remove(id) => {
                if self
                    .account_ui
                    .account(&id)
                    .is_some_and(|state| state.account.registry_key().is_some())
                {
                    self.account_ui.table.confirm_in_use = self.cards_on_account(&id);
                    self.account_ui.table.menu = Some(id.clone());
                    self.account_ui.table.confirm_remove = Some(id.clone());
                    return dialog_ui::Question::ForgetHome
                        .focus(table::forget_cancel_id(&id), table::forget_confirm_id(&id));
                }
                Task::none()
            }
            Action::RemoveCancel => match self.account_ui.table.confirm_remove.take() {
                // Back in the menu, on the item that asked.
                Some(id) => iced::widget::operation::focus(table::forget_item_id(&id))
                    .map(cosmic::Action::App),
                None => Task::none(),
            },
            Action::RemoveConfirm(id) => self.remove_account(id),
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
            Action::Removed { id, result } => {
                let result = result.map(|removed| *removed);
                self.account_ui.removing.remove(&id);
                let account = self.account_ui.account(&id);
                let name = account.map(|state| self.account_ui.display_name(state));
                let provider = account.map(|state| state.account.provider);
                let key = NoticeKey::AccountRemove(id.clone());
                let notice = match result {
                    Ok((registry, left_behind)) => {
                        self.account_ui.set_registry(registry);
                        // It is forgotten; only what it left behind went
                        // wrong. A clean removal withdraws what an earlier
                        // attempt said.
                        left_behind.map(|error| {
                            TransientNotice::error(format!(
                                "The account could not be removed completely: {error}"
                            ))
                        })
                    }
                    // Refused before anything was admitted, so the account
                    // is still listed and still works.
                    Err(RequestError::Refused(refusal)) => Some(TransientNotice::warning(format!(
                        "{}, so {} was not removed. Try again in a moment.",
                        refusal.cause(),
                        name.as_deref().unwrap_or("the account")
                    ))),
                    // Nothing came back to say what changed, so the account
                    // stays as last listed.
                    Err(RequestError::Failed(error)) => Some(TransientNotice::error(format!(
                        "{} could not be removed: {error}",
                        name.as_deref().unwrap_or("The account")
                    ))),
                };
                match notice {
                    Some(notice) => self.status = Some(notice.with_key(key).answering_request()),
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
                self.account_ui.table.menu = id;
                self.account_ui.table.provider_menu = None;
                self.account_ui.table.confirm_remove = None;
                self.account_ui.table.add_menu = false;
                Task::none()
            }
            Action::OwnCodexConfig(own) => {
                self.account_ui.table.own_codex_config = own;
                Task::none()
            }
            Action::AddMenu(open) => {
                self.account_ui.table.add_menu = open;
                if open {
                    self.account_ui.table.menu = None;
                    self.account_ui.table.provider_menu = None;
                }
                Task::none()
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
                let history = &mut self.account_ui.table.history;
                if !history.remove(&provider) {
                    history.insert(provider);
                }
                Task::none()
            }
            Action::ProviderMenu(provider) => {
                self.account_ui.table.close_popups();
                self.account_ui.table.provider_menu = provider;
                Task::none()
            }
            Action::ChartRange(range) => {
                if self.account_ui.table.range == range {
                    return Task::none();
                }
                self.account_ui.table.range = range;
                self.refresh_forecasts()
            }
        }
    }

    fn account_probed(&mut self, reply: Reply) -> Task<Message> {
        let id = reply.account_id().clone();
        let Some(state) = self.account_ui.account(&id) else {
            return Task::none();
        };
        let provider = state.account.provider;
        let installed = self.account_ui.cli_installed(provider);
        let watch = self.login_watch(&id);
        let now = now_ms();
        let state = self.account_ui.account_mut(&id).expect("account checked");
        let Some(completion) = state.probe.complete(reply, installed, watch, now) else {
            return Task::none();
        };
        let Completion::Applied(effects) = completion else {
            state.queued = None;
            return self.routing_probe_finished(&id);
        };
        if effects.clear_login_terminal {
            state.sign_in_terminal = None;
        }
        let present = state.probe.present();
        let registry_key = state.account.registry_key();
        self.account_ui.now_ms = now;
        let routing = self.routing_probe_finished(&id);
        if let Some(catalog) = effects.catalog
            && self.account_ui.take_catalog(provider, catalog, now)
        {
            self.refresh_chat_drafts();
        }
        if !present && self.account_ui.popover.as_ref() == Some(&id) {
            self.close_account_popover();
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
        Task::batch([remember, publish, self.probe_queued(provider), routing])
    }

    /// Records who a registered account's home reported it is.
    ///
    /// A managed account's address is remembered, so the next sign-in can be
    /// told apart from it before this window has probed it. A home that
    /// reports another login than the one it was added with had its
    /// credentials replaced: that is reported and requires an explicit
    /// acceptance, even when the reader started the sign-in themselves.
    fn remember_identity(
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
    fn report_login_change(&mut self, id: &AccountId) {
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
        self.status = Some(TransientNotice::error(format!(
            "{name} is now signed in to a different login ({now}) than it was added with. Sign it in again, or remove it."
        )));
    }

    /// A synchronous fence covering discovery and terminals awaiting spawn.
    fn codex_browser_busy(&self) -> bool {
        self.account_ui.browser_preparing || self.account_ui.preparing_browser_login.is_some() || self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && !matches!(self.cards.get(&card.id), Some(CardRuntime::Failed(_)))
                && matches!(&card.kind, CardKind::Terminal(session)
                    if account::login::is_codex_browser(&session.launch) && !terminal_ended(session))
        })
    }

    /// Finds the CLI to sign in with off the interface thread, as probes do.
    fn sign_in(&mut self, id: AccountId, device: bool) -> Task<Message> {
        let Some(account) = self
            .account_ui
            .account(&id)
            .map(|state| state.account.clone())
        else {
            return Task::none();
        };
        if self.account_sign_in_running(&account) {
            self.status = Some(TransientNotice::warning(
                "This account is already signing in. Finish or close its sign-in terminal first.",
            ));
            return Task::none();
        }
        let owner = self
            .account_ui
            .account(&id)
            .expect("account checked above")
            .owner;
        if account.provider == Provider::Codex && !device && self.codex_browser_busy() {
            self.status = Some(TransientNotice::warning(account::login::BUSY));
            return Task::none();
        }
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
                        _ => Err("The device did not prepare its provider login".into()),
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
            let program = tokio::task::spawn_blocking(move || {
                if account.provider == Provider::Codex && !device {
                    browser_login_available()?;
                }
                probe::find_executable(account.provider.executable(), search_path.as_deref())
                    .map(|program| (program, search_path))
                    .ok_or_else(|| {
                        format!("{} is not installed", probe::cli_name(account.provider))
                    })
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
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
    fn open_login(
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

    fn open_login_prepared(
        &mut self,
        id: &AccountId,
        _provider: Provider,
        device: bool,
        program: Result<(PathBuf, Option<std::ffi::OsString>), String>,
    ) -> Task<Message> {
        let program = match program {
            Ok(program) => Some(program),
            Err(error) => {
                self.status = Some(TransientNotice::warning(error));
                return Task::none();
            }
        };
        let Some(state) = self.account_ui.account(id) else {
            return Task::none();
        };
        // Discovery is asynchronous: another request may have opened this
        // home's login before this one found the CLI.
        if self.account_sign_in_running(&state.account) {
            self.status = Some(TransientNotice::warning(
                "This account is already signing in. Finish or close its sign-in terminal first.",
            ));
            return Task::none();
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
            self.status = Some(TransientNotice::error(format!(
                "{} could not be started to sign in.",
                state.name()
            )));
            return Task::none();
        };
        let title = format!("Sign in to {}", state.name());
        let now = now_ms();
        if let Some(state) = self.account_ui.account_mut(id) {
            state.begin_sign_in(now);
        }
        let (task, terminal) = self.open_login_terminal(launch, title);
        if let Some(state) = self.account_ui.account_mut(id) {
            state.sign_in_terminal = Some(terminal);
        }
        task
    }

    fn login_watch(&self, id: &AccountId) -> LoginWatch {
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

    fn refresh_login_watch(&mut self, id: &AccountId, now: Millis) {
        let watch = self.login_watch(id);
        if let Some(state) = self.account_ui.account_mut(id)
            && state.probe.watch_login(watch, now)
        {
            state.sign_in_terminal = None;
        }
    }

    fn finish_login_preparation(&mut self, id: &AccountId, owner: u64) -> bool {
        // Release only this request's reservation, never a replacement home's.
        self.account_ui.preparing_logins.remove(&owner);
        if self.account_ui.preparing_browser_login == Some(owner) {
            self.account_ui.preparing_browser_login = None;
        }
        self.account_ui
            .account(id)
            .is_some_and(|state| state.owner == owner)
    }

    pub(super) fn expected_account_login(&self, account: &Account) -> Option<Identity> {
        account
            .registry_key()
            .and_then(|key| self.account_ui.registry.find(key))
            .map(|registered| registered.identity())
    }
    pub(super) fn account_login_change(&self, account: &Account) -> Option<String> {
        let state = self.account_ui.account(&account.id())?;
        if &state.account != account {
            return None;
        }
        match self.account_ui.login_conflict(state)? {
            conflict @ LoginConflict::Changed { .. } => Some(conflict.detail()),
            _ => None,
        }
    }

    pub(super) fn account_sign_in_running(&self, account: &Account) -> bool {
        let listed = self
            .account_ui
            .account(&account.id())
            .filter(|state| state.account == *account);
        if listed.is_some_and(|state| self.account_ui.preparing_logins.contains(&state.owner)) {
            return true;
        }
        let failed = |card: CardId| matches!(self.cards.get(&card), Some(CardRuntime::Failed(_)));
        // Within an update the workspace or the accounts may have moved on
        // from the index, which the update's end brings up to date.
        if !self.sign_ins_current() {
            return self
                .running_sign_ins()
                .any(|(card, launch)| !failed(card) && signs_in(account, launch));
        }
        self.sign_ins.running.iter().any(|sign_in| {
            !failed(sign_in.card)
                && if listed.is_some() {
                    sign_in.accounts.contains(account)
                } else {
                    signs_in(account, &sign_in.launch)
                }
        })
    }

    /// The open terminals running a provider's sign-in whose process has not
    /// ended, whether or not their runtime failed. A pass over every card.
    fn running_sign_ins(&self) -> impl Iterator<Item = (CardId, &LaunchRecipe)> {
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
    fn sign_ins_current(&self) -> bool {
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
    pub(super) fn sync_sign_ins(&mut self) {
        if self.sign_ins_current() {
            return;
        }
        if self.sign_ins.source.as_ptr() != Arc::as_ptr(&self.durable) {
            let running = self
                .running_sign_ins()
                .map(|(card, launch)| RunningSignIn {
                    card,
                    launch: launch.clone(),
                    accounts: Vec::new(),
                })
                .collect();
            self.sign_ins.running = running;
            self.sign_ins.source = Arc::downgrade(&self.durable);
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
    }

    /// Opens a terminal running a provider's login, which keeps no
    /// transcript (see [`is_sign_in`]), and names it for what it is doing.
    fn open_login_terminal(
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
        let task = self.insert_terminal_card(session, None);
        let card = self
            .durable
            .cards
            .iter()
            .find(
                |card| matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal),
            )
            .map(|card| card.id);
        if let Some(card) = card
            && let Some(state) = self.card_state_mut(card)
        {
            state.title = title;
        }
        (task, terminal)
    }

    /// The open card running a sign-in to `home`, if any.
    fn sign_in_card(&self, provider: Provider, home: &Path) -> Option<CardId> {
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

    /// Takes up the sign-ins an earlier run left pending: one whose terminal
    /// this window restored carries on as if nothing happened, and one old
    /// enough that no window can still be running it is asked who it signed
    /// in as, which registers or deletes it.
    fn recover_logins(&mut self) {
        let Some(homes) = self.account_ui.homes.clone() else {
            return;
        };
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
            self.account_ui.logins.push(Login {
                provider: pending.provider,
                key: pending.key,
                home,
                phase: LoginPhase::Waiting,
                attempts: 0,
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
    }

    /// Links an existing provider home without copying, signing out, or
    /// taking ownership of any files in it. Validation and the registry write
    /// run off the interface thread.
    fn link_account_home(&mut self) -> Task<Message> {
        let Some((provider, raw_path)) = self.account_ui.table.link.clone() else {
            return Task::none();
        };
        if self.account_ui.table.linking {
            return Task::none();
        }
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
    fn add_account(&mut self, provider: Provider, device: bool) -> Task<Message> {
        if crate::device::is_remote() {
            let copy_codex_config = self.account_ui.table.own_codex_config;
            self.account_ui.table.close_popups();
            self.close_account_popover();
            return cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || {
                    remote_lifecycle(account::remote::Operation::Create {
                        provider,
                        copy_codex_config,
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
                "Accounts cannot be added: this system offers no data directory.",
            ));
            return Task::none();
        };
        if provider == Provider::Codex && !device {
            if self.codex_browser_busy() {
                self.status = Some(TransientNotice::warning(account::login::BUSY));
                return Task::none();
            }
            self.account_ui.browser_preparing = true;
        }
        self.prepare_account_home(homes, provider, device, None)
    }

    fn use_code_for_blocked_login(&mut self, key: uuid::Uuid) -> Task<Message> {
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
                    "Accounts cannot be added: this system offers no data directory.",
                )
                .with_key(NoticeKey::SignIn(key))
                .answering_request(),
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

    fn prepare_account_home(
        &self,
        homes: Homes,
        provider: Provider,
        device: bool,
        recovery: Option<BlockedCodeRecovery>,
    ) -> Task<Message> {
        let codex_config = if self.account_ui.table.own_codex_config {
            account::home::CodexConfig::Copy
        } else {
            account::home::CodexConfig::Shared
        };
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
                if provider == Provider::Codex && !device {
                    browser_login_available()?;
                }
                let program = probe::find_executable(provider.executable(), search_path.as_deref())
                    .ok_or_else(|| format!("{} is not installed", probe::cli_name(provider)))?;
                let system = Account::system(provider).resolved_home();
                let create = || homes.create_with_config(provider, system.as_deref(), codex_config);
                let (key, home) = match &store {
                    Some(store) => store.create_pending(&homes, provider, now_ms(), create),
                    None => create(),
                }
                .map_err(|error| format!("Its home could not be created and recorded: {error}"))?;
                Ok((key, home, program, search_path))
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::AccountUi(Action::HomeReady {
                provider,
                device,
                recovery,
                result,
            })
        })
    }

    fn open_account_login(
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
                let notice = TransientNotice::error(format!(
                    "{} {} account could not be added: {error}",
                    article(provider, true),
                    provider.label()
                ))
                .answering_request();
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
                TransientNotice::error(format!(
                    "{} could not be started to sign in.",
                    probe::cli_name(provider)
                )),
            );
            if source.is_some() {
                return self.discard_cancelled_code_home(key, home);
            }
            return self.discard_home(key, provider);
        };
        self.begin_account_login(provider, key, home, launch, source)
    }

    fn account_home_failed(&mut self, source: Option<usize>, mut notice: TransientNotice) {
        if let Some(index) = source {
            let login = &mut self.account_ui.logins[index];
            login.phase = LoginPhase::CallbackBlocked;
            notice = notice.with_key(NoticeKey::SignIn(login.key));
        }
        self.status = Some(notice);
    }

    fn discard_cancelled_code_home(&mut self, key: uuid::Uuid, home: PathBuf) -> Task<Message> {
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

    fn begin_account_login(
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
    fn discard_home(&self, key: uuid::Uuid, provider: Provider) -> Task<Message> {
        self.discard_home_via(key, provider, remote_lifecycle::<Settled>)
    }

    fn discard_home_via(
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
    fn check_logins(&mut self) -> Task<Message> {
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

    fn check_waiting_logins(&mut self, now: Millis) -> Task<Message> {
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
    fn close_offstrip_sign_in(&mut self, card: CardId, requested: bool) -> Task<Message> {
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
    fn close_settled_sign_in(&mut self, provider: Provider, home: &Path) -> Task<Message> {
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

    fn verify_login(&mut self, key: uuid::Uuid) -> Task<Message> {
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
        if browser_terminal.is_some_and(|(_, blocked)| blocked) {
            login.phase = LoginPhase::CallbackBlocked;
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
                            "The device did not verify its provider login".into(),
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
                    Err(error) => Outcome::Failed(error.to_string()),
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

    fn login_verified(&mut self, key: uuid::Uuid, outcome: Outcome) -> Task<Message> {
        let outcome = match outcome {
            Outcome::Answered {
                ref identity,
                ref snapshot,
                ..
            } if identity.is_some() && snapshot.status == UsageStatus::NeedsLogin => {
                // The CLI can retain an identity after its credentials have
                // expired. Keep the configured home pending and retry rather
                // than register it or mistake this for a cancelled sign-in.
                Outcome::Failed("The provider needs this account to sign in again".into())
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
        let login = &mut self.account_ui.logins[index];
        let (identity, snapshot) = match outcome {
            Outcome::Answered {
                identity, snapshot, ..
            } => (identity, snapshot),
            // A CLI that cannot say who it signed in as right now is asked
            // again a little later. A login that cannot be confirmed at all
            // is neither added nor thrown away: it stays pending, and the
            // next start asks again.
            Outcome::Failed(_) | Outcome::Busy => {
                if login.attempts < LOGIN_ATTEMPTS {
                    login.phase = LoginPhase::Waiting;
                    login.next_check = now + LOGIN_RETRY * Millis::from(login.attempts);
                    return Task::none();
                }
                let login = self.account_ui.logins.remove(index);
                // A sign-in left over from an earlier run is taken up quietly,
                // unless this run already said something about it: that report
                // would still claim cagents is trying, so it gives way to this.
                if !login.recovered || self.notice_stands(NoticeKey::SignIn(key)) {
                    self.status = Some(
                        TransientNotice::warning(format!(
                            "{} could not say which account signed in. cagents will check again the next time it starts.",
                            probe::cli_name(login.provider)
                        ))
                        .with_key(NoticeKey::SignIn(key)),
                    );
                }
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
            login.phase = LoginPhase::Discarding;
            return self.discard_home(key, provider);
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
    fn login_refused(&mut self, index: usize, refusal: Refusal) {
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
        self.status = Some(TransientNotice::warning(notice).with_key(NoticeKey::SignIn(key)));
    }

    fn login_settled(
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
                        TransientNotice::warning(format!(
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
                        TransientNotice::error(format!(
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
                    TransientNotice::warning(format!(
                        "The new {provider} account could not be saved yet. cagents will try again."
                    ))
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
                self.status =
                    Some(TransientNotice::success(added).with_key(NoticeKey::SignIn(key)));
                self.close_settled_sign_in(login.provider, &login.home)
            }
            Ok(Settled::Duplicate { existing, registry }) => {
                if let Some(registry) = registry {
                    self.account_ui.set_registry(registry);
                }
                let name = self
                    .account_ui
                    .account(&existing)
                    .map(|state| self.account_ui.display_name(state))
                    .unwrap_or_else(|| "an account you already have".into());
                self.status = Some(
                    TransientNotice::warning(format!("That login is already added as {name}."))
                        .with_key(NoticeKey::SignIn(key)),
                );
                self.close_settled_sign_in(login.provider, &login.home)
            }
            Ok(Settled::Abandoned(registry)) => {
                if let Some(registry) = registry {
                    self.account_ui.set_registry(registry);
                }
                // Nothing is left to save, so an earlier retry warning is moot.
                self.resolve_notice(NoticeKey::SignIn(key));
                self.close_settled_sign_in(login.provider, &login.home)
            }
            Err(error) => {
                let provider = login.provider.label();
                let message = if matches!(
                    login.phase,
                    LoginPhase::Discarding | LoginPhase::CallbackBlocked
                ) {
                    format!("The unfinished {provider} sign-in could not be discarded.")
                } else {
                    format!("The new {provider} account could not be saved.")
                };
                self.status = Some(
                    TransientNotice::error(message)
                        .with_details(error.to_string())
                        .with_key(NoticeKey::SignIn(key)),
                );
                Task::none()
            }
        }
    }

    /// Uses the same scoped daemon lifecycle operation on this device and
    /// remote devices. Managed deletion is unsupported; linked forget keeps
    /// all files and still requires the daemon's live-owner reservation.
    fn remove_account(&mut self, id: AccountId) -> Task<Message> {
        self.remove_account_via(id, remote_lifecycle::<(Registry, Option<String>)>)
    }

    fn remove_account_via(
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

    /// The account of `provider` with the most to spare, where the reader
    /// leaves the choice to cagents: the provider has no default account and
    /// the pane's project chose none.
    pub(super) fn most_to_spare(&self, provider: Provider) -> Option<&forecast::NextUp> {
        let registry = &self.account_ui.registry;
        if !registry.automatic(provider)
            || self.accounts_project().is_some_and(|(_, _, repository)| {
                registry.project_choice(repository, provider).is_some()
            })
        {
            return None;
        }
        // The forecast is a tick old at most; an account archived or found
        // in conflict since then is no longer one work can start on.
        let state = &self.account_ui;
        state.forecasts.next_up.get(&provider).filter(|next| {
            state.account(&next.account).is_some_and(|account| {
                table::listed(state, account)
                    && state.listed(account)
                    && state.login_conflict(account).is_none()
            })
        })
    }

    /// Which of `provider`'s accounts new work started from the pane's
    /// project, or outside one, starts on, and whether the reader chose it
    /// or cagents does. None where the project's own choice decides, which
    /// the pane tags "This project".
    pub(super) fn starts_new_work(&self, provider: Provider) -> Option<StartsNewWork> {
        let registry = &self.account_ui.registry;
        if registry.automatic(provider)
            && self.accounts_project().is_some_and(|(_, _, repository)| {
                registry.project_choice(repository, provider).is_some()
            })
        {
            return None;
        }
        self.account_ui.starts_new_work(provider, now_ms())
    }

    /// The account `provider` starts new work on outside a project.
    pub(super) fn default_account(&self, provider: Provider) -> Account {
        self.account_ui.new_work_account(provider, now_ms())
    }

    pub(super) fn automatic_accounts_for_directory(
        &self,
        provider: Provider,
        directory: &Path,
    ) -> bool {
        self.account_ui.registry.automatic(provider)
            && self
                .project_for_directory(directory)
                .is_none_or(|(_, _, repository)| {
                    self.account_ui
                        .registry
                        .project_choice(repository, provider)
                        .is_none()
                })
    }

    /// Keep an account until the provider reports exhaustion. Alternatives
    /// need current successful quota evidence and a nonconflicting identity.
    pub(super) fn automatic_account(&self, current: &Account) -> Option<Account> {
        self.account_ui.automatic_alternate(current, now_ms())
    }

    pub(super) fn routing_account_blocked(&self, current: &Account) -> bool {
        self.account_ui.routing_blocked(current, now_ms())
    }

    pub(super) fn available_routing_account(&self, current: &Account) -> Option<Account> {
        self.account_ui.available_alternate(current, now_ms())
    }

    pub(super) fn routing_account_available(&self, account: &Account) -> bool {
        self.account_ui.account(&account.id()).is_some_and(|state| {
            state.account == *account
                && self.account_ui.listed(state)
                && self.account_ui.usage_available_for_routing(state, now_ms())
        })
    }

    /// While Send checks stale backups, prefer the first confirmed account in
    /// the account list. Report whether an earlier account is still checking.
    pub(super) fn routing_alternate_in_order(
        &self,
        current: &Account,
        remaining: &BTreeSet<AccountId>,
        confirmed_before_timeout: Option<&BTreeSet<AccountId>>,
    ) -> Option<(Account, bool)> {
        let now = now_ms();
        let mut earlier_pending = false;
        for candidate in self.account_ui.alternate_accounts(current) {
            if confirmed_before_timeout.is_none_or(|ids| ids.contains(&candidate.id))
                && self.account_ui.usage_available_for_routing(candidate, now)
            {
                return Some((candidate.account.clone(), earlier_pending));
            }
            earlier_pending |= remaining.contains(&candidate.id);
        }
        None
    }

    /// The longest known worktree or repository root containing `directory`
    /// determines its project. This is a short in-memory scan only when
    /// starting work or drawing the Accounts pane; no filesystem query is needed.
    pub(super) fn project_for_directory(
        &self,
        directory: &Path,
    ) -> Option<(ProjectId, &str, &Path)> {
        self.sidebar_model
            .projects
            .iter()
            .flat_map(|project| {
                std::iter::once(project.repository.as_path())
                    .chain(
                        project.repository.parent().filter(|parent| {
                            sidebar::is_primary_worktree(&project.repository, parent)
                        }),
                    )
                    .chain(
                        project
                            .worktrees
                            .iter()
                            .map(|worktree| worktree.path.as_path()),
                    )
                    .filter_map(move |root| {
                        directory
                            .starts_with(root)
                            .then_some((root.components().count(), project))
                    })
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, project)| {
                (
                    project.id,
                    project.name.as_str(),
                    project.repository.as_path(),
                )
            })
    }

    /// The name of the project holding `directory`, and the roots its work
    /// runs in: its repository and every worktree it has.
    pub(super) fn project_roots(&self, directory: &Path) -> Option<(String, Vec<PathBuf>)> {
        let (id, name, _) = self.project_for_directory(directory)?;
        let project = self
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.id == id)?;
        let roots = std::iter::once(project.repository.clone())
            .chain(
                project
                    .repository
                    .parent()
                    .filter(|parent| sidebar::is_primary_worktree(&project.repository, parent))
                    .map(Path::to_path_buf),
            )
            .chain(
                project
                    .worktrees
                    .iter()
                    .map(|worktree| worktree.path.clone()),
            )
            .collect();
        Some((name.to_owned(), roots))
    }

    /// A channel owns its project even when its displayed workspace path is
    /// unavailable or has changed. The Accounts pane uses the selected scope,
    /// then falls back to the worktree path when no channel is selected.
    pub(super) fn accounts_project(&self) -> Option<(ProjectId, &str, &Path)> {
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

    pub(super) fn default_account_for_directory(
        &self,
        provider: Provider,
        directory: &Path,
    ) -> Account {
        let Some((_, _, repository)) = self.project_for_directory(directory) else {
            return self.default_account(provider);
        };
        let preferred = self.account_ui.registry.project_default_account(
            repository,
            provider,
            self.account_ui.homes.as_ref(),
        );
        let preferred = self
            .account_ui
            .account(&preferred.id())
            .map_or(preferred.clone(), |state| state.account.clone());
        if self.automatic_accounts_for_directory(provider, directory) {
            self.automatic_account(&preferred).unwrap_or(preferred)
        } else {
            preferred
        }
    }

    /// The account named `id`, if it is still known.
    pub(super) fn known_account(&self, id: &AccountId) -> Option<Account> {
        self.account_ui
            .account(id)
            .map(|state| state.account.clone())
    }

    /// What the reader calls the known account `id`, as its pickers name it.
    pub(super) fn account_label(&self, id: &AccountId) -> Option<String> {
        self.account_ui
            .account(id)
            .map(|state| self.account_ui.display_name(state))
    }

    /// The account a conversation launched as `recipe` runs on, if it is
    /// one cagents knows.
    pub(super) fn chat_account(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Option<AccountId> {
        self.running_account(provider, recipe)
            .map(|account| account.id.clone())
    }

    pub(super) fn chat_account_is_listed(&self, provider: Provider, recipe: &LaunchRecipe) -> bool {
        self.running_account(provider, recipe)
            .is_some_and(|account| account.listed)
    }

    pub(super) fn resume_account_label(&self, session: &crate::chat::Session) -> String {
        self.running_account(session.launch.provider, &session.launch.recipe)
            .map_or_else(
                || "Original account".into(),
                |account| account.label.clone(),
            )
    }

    /// What the reader calls the account a conversation launched as `recipe`
    /// runs on, as its composer's account picker names it.
    pub(super) fn chat_account_name(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
    ) -> Option<&str> {
        self.running_account(provider, recipe)
            .map(|account| account.label.as_str())
    }

    /// The account a conversation launched as `recipe` runs on, by the home
    /// its recipe points the provider's CLI at, if it is one cagents knows.
    fn running_account(&self, provider: Provider, recipe: &LaunchRecipe) -> Option<&Choice> {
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
    pub(super) fn chat_accounts(
        &self,
        provider: Provider,
        recipe: &LaunchRecipe,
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
        let gauge = current.and_then(|current| current.gauge.as_ref());
        if !choosable && gauge.is_none() {
            return None;
        }
        Some(ChatAccounts {
            current: current.map_or("Other home", |current| current.label.as_str()),
            gauge,
            choosable,
            choices: AccountChoices {
                accounts: &offered.accounts,
                current: running,
            },
        })
    }

    /// How many open conversations and terminals run on account `id`.
    fn cards_on_account(&self, id: &AccountId) -> usize {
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

    /// Whether a conversation on `provider` is open in some pane.
    fn chat_open_on(&self, provider: Provider) -> bool {
        self.durable.cards.iter().any(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Chat(session) if session.launch.provider == provider)
        })
    }

    /// The per-provider default choices the settings pane offers.
    pub(super) fn default_account_choices(&self) -> Vec<(Provider, Vec<DefaultChoice>)> {
        let state = &self.account_ui;
        Account::PROVIDERS
            .into_iter()
            .filter(|provider| state.uses(*provider))
            .map(|provider| {
                (
                    provider,
                    state
                        .of(provider)
                        // The default is always listed, so the choice shows
                        // what new conversations actually start on.
                        .filter(|account| {
                            account.usage().present
                                || !account.account.is_system()
                                || state.registry.is_default(&account.account)
                        })
                        .map(|account| DefaultChoice {
                            id: account.id.clone(),
                            label: state.display_name(account),
                            selected: !state.registry.automatic(provider)
                                && state.registry.is_default(&account.account),
                        })
                        .collect(),
                )
            })
            .collect()
    }

    pub(super) fn status_bar(&self) -> Option<Element<'_, Message>> {
        if !self.settings.show_status_bar {
            return None;
        }
        let now = self.account_ui.now_ms;
        let compact = self.window_width < COMPACT_WIDTH;
        let chips: Vec<Element<'_, Message>> = Account::REPORTED
            .into_iter()
            .filter_map(|provider| self.provider_chip(provider, now, compact))
            .collect();
        let bar = widget::container(
            widget::row::with_children(vec![
                widget::row::with_children(chips)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .into(),
                iced::widget::Space::new().width(Length::Fill).into(),
                widget::row::with_children(vec![
                    // Read-only, beside the device chooser it describes.
                    self.device_load_status(compact),
                    widget::container(design::vertical_rule())
                        .height(12)
                        .padding(Padding::from([0.0, space::XXS]))
                        .into(),
                    self.phone_status_control(),
                    self.device_status_control(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .into(),
            ])
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .height(STATUS_BAR_HEIGHT - design::BORDER_WIDTH)
        // The rule above runs to the window edge; the trailing control stays
        // out of the resize border.
        .padding(Padding {
            right: space::S + self.trailing_edge_inset(),
            ..Padding::from([0.0, space::S])
        })
        .align_y(Alignment::Center);
        Some(
            widget::column::with_children(vec![design::horizontal_rule(), bar.into()])
                .width(Length::Fill)
                .into(),
        )
    }

    /// The account a provider's chip reports, and how many more the popover
    /// lists: the one new conversations use. That is the chosen default, or,
    /// in Automatic mode while the default cannot take work, the signed-in
    /// plan new work switches to. An account that is only still being
    /// checked leads as itself; failing that, the first listed.
    fn chip_lead(&self, provider: Provider) -> Option<(&AccountState, usize)> {
        let state = &self.account_ui;
        if !state.uses(provider) {
            return None;
        }
        let present: Vec<&AccountState> = state
            .of(provider)
            .filter(|account| state.shown_in_switcher(account))
            .collect();
        let used = self.default_account(provider).id();
        let lead = present
            .iter()
            .find(|account| account.id == used)
            .or_else(|| {
                present
                    .iter()
                    .find(|account| state.registry.is_default(&account.account))
            })
            .or_else(|| present.first())
            .copied()?;
        Some((lead, present.len() - 1))
    }

    /// A provider's chip: [`Self::chip_lead`]'s figures, for the rows the
    /// reader chose to preview.
    fn provider_chip(
        &self,
        provider: Provider,
        now: Millis,
        compact: bool,
    ) -> Option<Element<'_, Message>> {
        let mode = self.settings.account_usage_display;
        let state = &self.account_ui;
        let (lead, others) = self.chip_lead(provider)?;
        let name = if others > 0 {
            format!("{} ({})", lead.name(), state.display_name(lead))
        } else {
            lead.name().to_owned()
        };
        let selected = self.settings.usage_preview_rows.get(provider.executable());
        let mut previews = preview_chips(lead, &name, now, selected, mode);
        // Only a deliberately empty selection leaves no preview: the chip is
        // then just the provider.
        let mut summary = previews.first().cloned().unwrap_or_else(|| Chip {
            text: lead.name().to_owned(),
            usage_fraction: None,
            tone: ChipTone::Current,
            essential: true,
            tooltip: RichTip::new(format!("{name} usage · no preview rows selected")),
        });
        if previews.len() > 1 {
            summary.tooltip = previews.iter().skip(1).fold(summary.tooltip, |tip, chip| {
                tip.append(chip.tooltip.clone())
            });
        }
        if previews.is_empty() {
            previews.push(summary.clone());
        }
        if others > 0 {
            summary.tooltip = summary.tooltip.note(format!(
                "{others} more {} account{}",
                lead.name(),
                if others == 1 { "" } else { "s" }
            ));
        }
        let popover_account = self
            .account_popover()
            .filter(|account| account.account.provider == provider);
        let open = popover_account.is_some() && !self.modal_is_open();
        let mut items: Vec<Element<'_, Message>> = vec![
            widget::icon(crate::ui_controls::provider_icon(provider))
                .size(CHIP_ICON_SIZE)
                .into(),
        ];
        for preview in previews {
            if let Some(fraction) = preview.usage_fraction {
                items.push(crate::interaction::tooltip(
                    crate::ui_controls::budget_radial_toned(fraction, preview.tone.ring_tone()),
                    preview.tooltip.clone(),
                ));
            }
            if !compact || preview.essential {
                items.push(
                    design::caption(preview.text)
                        .wrapping(cosmic::iced::widget::text::Wrapping::None)
                        .class(preview.tone.text_class())
                        .into(),
                );
            }
        }
        if others > 0 && !compact {
            items.push(
                design::caption(format!("+{others}"))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        let button = widget::button::custom(
            widget::row::with_children(items)
                .spacing(design::GRID_UNIT * 1.5)
                .align_y(Alignment::Center),
        )
        .name(summary.tooltip.plain())
        .id(chip_id(provider))
        .selected(open)
        .class(crate::ui_controls::control_style(open, None))
        .height(CHIP_HEIGHT)
        .padding(Padding::from([0.0, design::GRID_UNIT * 1.5]))
        .on_press(Message::AccountUi(Action::Popover(Some(
            popover_account.map_or_else(|| lead.id.clone(), |account| account.id.clone()),
        ))));
        let anchor = crate::interaction::tooltip(button, summary.tooltip);
        Some(self.chrome_popover(chrome_ui::Popup::Account(provider), anchor, open))
    }

    /// What provider `provider`'s open popover shows: the account it is on,
    /// and the provider's others to switch to. `None` while it isn't open.
    pub(super) fn account_popover_content(
        &self,
        provider: Provider,
    ) -> Option<Element<'_, Message>> {
        let shown = self
            .account_popover()
            .filter(|account| account.account.provider == provider)?;
        let now = self.account_ui.now_ms;
        let (_, others) = self.chip_lead(provider)?;
        // The details start where the switcher's rows start their content,
        // inside the rows' highlight, so the provider's glyph and the
        // account's name stand on the rows' gauge and name columns.
        let mut sections = vec![
            widget::container(self.account_details(shown, now, Placement::Popover))
                .padding([0.0, design::list::INSET])
                .into(),
        ];
        if others > 0 {
            sections.push(design::horizontal_rule());
            sections.push(self.account_switcher(provider, &shown.id, now));
        }
        Some(self.account_popover_body(provider, sections))
    }

    fn account_popover_body<'a>(
        &self,
        provider: Provider,
        sections: Vec<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        // Reserve the status bar and a small separation from the window edge.
        // The complete surface scrolls, so warnings and every account remain
        // reachable even when their labels span several lines.
        let height = (self.window_height - CHIP_HEIGHT - 2.0 * space::XS).max(0.0);
        widget::container(crate::ui_controls::popover_scroll(
            widget::column::with_children(sections).spacing(space::S),
            widget::Id::new(format!("account-popover-{}", provider.executable())),
            height,
            crate::ui_controls::SCROLLING_FRAME,
        ))
        .width(account_popover_width())
        .into()
    }

    /// The popover's list of every account of a provider and its usage figure,
    /// to select a Cagents-managed default or inspect an Omp login.
    fn account_switcher<'a>(
        &'a self,
        provider: Provider,
        shown: &AccountId,
        now: Millis,
    ) -> Element<'a, Message> {
        let mode = self.settings.account_usage_display;
        let state = &self.account_ui;
        // The account the pane names as having the most to spare, so the
        // two agree.
        let next_up = self.most_to_spare(provider);
        let starts = self.starts_new_work(provider);
        let rows: Vec<Element<'a, Message>> = state
            .of(provider)
            .filter(|account| state.shown_in_switcher(account))
            .map(|account| {
                let selected = &account.id == shown;
                let conflict = state.login_conflict(account);
                let mut items: Vec<Element<'a, Message>> = Vec::new();
                let summary = choice_chip(account, now, mode);
                match conflict
                    .is_none()
                    .then_some(summary.usage_fraction)
                    .flatten()
                {
                    Some(fraction) => items.push(crate::ui_controls::budget_radial_toned(
                        fraction,
                        summary.tone.ring_tone(),
                    )),
                    None => items.push(
                        iced::widget::Space::new()
                            .width(design::RADIAL_GAUGE_SIZE)
                            .height(design::RADIAL_GAUGE_SIZE)
                            .into(),
                    ),
                }
                // The login has the row's whole width, and its origin and
                // usage share the line under it: an address has no spaces
                // to wrap at, so beside the usage it ran under it. A long
                // login gives way in the middle, keeping the domain that
                // often tells two addresses apart.
                let (usage, tone) = match &conflict {
                    Some(conflict) => (conflict.label().to_owned(), summary.tone),
                    // Figures for a home that has gone are stale; the state
                    // takes the usage's place rather than fading off the
                    // origin beside it.
                    None if !account.usage().present => ("Unavailable".to_owned(), ChipTone::Stale),
                    None => (summary.text, summary.tone),
                };
                let name: Element<'a, Message> =
                    crate::ui_controls::fade_text(state.display_name(account).to_owned())
                        .edge(crate::ui_controls::FadeEdge::Middle)
                        .width(Length::Fill)
                        .into();
                // Which account new work starts on, and which has the most
                // to spare, each named the same as in the pane, so the two
                // are not mistaken for one another. The popover opens on the
                // account new work starts on, and choosing a row makes it the
                // default, so a checked row says only how it was chosen; the
                // full tag is for a row the check is not on, as while a
                // provider's or a conflicting login is inspected.
                let mut tags = Vec::new();
                if let Some((label, why)) = starts.as_ref().and_then(|starts| {
                    if selected {
                        starts.checked_tag(&account.id)
                    } else {
                        starts.tag(&account.id)
                    }
                }) {
                    tags.push(crate::interaction::tooltip(
                        design::caption(label).wrapping(cosmic::iced::widget::text::Wrapping::None),
                        why,
                    ));
                }
                if let Some(next) = next_up.filter(|next| next.account == account.id) {
                    // Why, as the pane's caption says it, so the tag does
                    // not sit unexplained above a forecast that runs the
                    // account out.
                    tags.push(crate::interaction::tooltip(
                        design::caption("Most to spare")
                            .wrapping(cosmic::iced::widget::text::Wrapping::None),
                        next.caption(state.forecasts.accounts.get(&account.id)),
                    ));
                }
                let name = if tags.is_empty() {
                    name
                } else {
                    widget::row::with_children(
                        std::iter::once(name).chain(tags).collect::<Vec<_>>(),
                    )
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into()
                };
                items.push(
                    widget::column::with_children(vec![
                        name,
                        widget::row::with_children(vec![
                            crate::ui_controls::FadeText::caption({
                                // An account named for where it lives is not
                                // told so twice.
                                state
                                    .account_origin(account)
                                    .filter(|origin| *origin != state.display_name(account))
                                    .map(Cow::into_owned)
                                    .unwrap_or_default()
                            })
                            .width(Length::Fill)
                            .into(),
                            design::caption(usage)
                                .class(tone.text_class())
                                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                                .into(),
                        ])
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .into(),
                    ])
                    .width(Length::Fill)
                    .into(),
                );
                // The account shown is checked; the fill is where the
                // keyboard and the pointer are.
                items.push(crate::ui_controls::choice_mark(selected));
                widget::button::custom(
                    widget::row::with_children(items)
                        .spacing(space::S)
                        .align_y(Alignment::Center),
                )
                .name(if account.account.is_brokered() || conflict.is_some() {
                    format!("View {} usage", state.display_name(account))
                } else if selected && starts.as_ref().is_some_and(|starts| starts.automatic) {
                    // Checked because cagents chose it, not because it is
                    // the default: no default is set while it chooses.
                    format!("{}, chosen automatically", state.display_name(account))
                } else {
                    format!("Use {} by default", state.display_name(account))
                })
                .description(
                    if selected
                        && conflict.is_none()
                        && !account.account.is_brokered()
                        && starts.as_ref().is_some_and(|starts| starts.automatic)
                    {
                        "Press to use it by default"
                    } else {
                        ""
                    },
                )
                .selected(selected)
                .class(crate::sidebar::menu_row_style())
                .padding([space::XS, space::S])
                .width(Length::Fill)
                .on_press(Message::AccountUi(Action::ShowAccount(account.id.clone())))
                .into()
            })
            .collect();
        crate::ui_controls::pointer_moves_focus(
            widget::column::with_children(rows)
                .spacing(space::XXS)
                .width(Length::Fill),
        )
    }

    /// Everything known about one account: the popover's content.
    fn account_details<'a>(
        &'a self,
        account: &'a AccountState,
        now: Millis,
        placement: Placement,
    ) -> Element<'a, Message> {
        let spacing = space::S;
        let mut rows: Vec<Element<'a, Message>> = vec![self.account_header(account, placement)];
        if let Some(conflict) = self.account_ui.login_conflict(account) {
            rows.push(
                design::body(conflict.label())
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .into(),
            );
            rows.push(
                design::caption(conflict.detail())
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
            let sign_in = match &conflict {
                LoginConflict::Changed { added_as, .. } => Some(format!("Sign in as {added_as}")),
                LoginConflict::Disputed { .. }
                | LoginConflict::Contradicted {
                    because: Contradiction::SeparateAllowances,
                    ..
                } => Some("Sign in again".to_owned()),
                _ => None,
            };
            if let Some(sign_in) = sign_in {
                rows.push(
                    crate::ui_controls::button::secondary(sign_in)
                        .on_press_maybe(
                            (!self.account_sign_in_running(&account.account))
                                .then(|| Message::AccountUi(Action::SignIn(account.id.clone()))),
                        )
                        .into(),
                );
            }
            rows.push(
                crate::ui_controls::button::secondary("Open Accounts")
                    .on_press(Message::AccountUi(Action::OpenPane))
                    .into(),
            );
        }
        if let Some(action) = self.account_ui.reported_login_action(account) {
            rows.push(
                crate::ui_controls::button::secondary(
                    self.account_ui.reported_login_label(account),
                )
                .on_press(Message::AccountUi(action))
                .into(),
            );
        }
        let sign_in = |label: &'static str| {
            crate::ui_controls::button::primary(label)
                .on_press_maybe(
                    (!self.account_sign_in_running(&account.account))
                        .then(|| Message::AccountUi(Action::SignIn(account.id.clone()))),
                )
                .into()
        };
        match &account.usage().snapshot {
            None if account.usage().failure.is_none() => {
                rows.push(design::caption("Checking usage…").into());
            }
            // No check of an ACP agent's sign-in has answered, so whether it
            // is signed in is unknown, and signing in is a way forward
            // whatever the failure was - except an agent that is not there.
            None if account.account.provider.speaks_acp()
                && !account.account.is_brokered()
                && self.account_ui.installed.get(&account.account.provider) != Some(&false) =>
            {
                rows.push(
                    design::caption(format!(
                        "cagents could not check whether {} is signed in. Sign in if it is not.",
                        account.name()
                    ))
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
                );
                rows.push(sign_in("Sign in"));
            }
            None => {}
            Some(snapshot) => match snapshot.status {
                UsageStatus::NeedsLogin => {
                    rows.push(
                        design::body("Signed out")
                            .class(cosmic::theme::Text::Custom(design::warning_text))
                            .into(),
                    );
                    rows.push(
                        design::caption(format!(
                            "{} no longer has a working login. Sign in again to see this account's usage.",
                            account.name()
                        ))
                        .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                        .into(),
                    );
                    rows.push(sign_in("Sign in"));
                }
                UsageStatus::Unavailable => {
                    rows.push(
                        design::caption(
                            snapshot
                                .detail
                                .clone()
                                .unwrap_or_else(|| "No usage is reported for this account".into()),
                        )
                        .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                        .into(),
                    );
                }
                UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited => {
                    rows.extend(snapshot.windows.iter().map(|window| {
                        let provider = account.account.provider;
                        let key = preview_window_key(provider, window);
                        let included = preview_row_included(
                            provider,
                            snapshot,
                            now,
                            self.settings
                                .usage_preview_rows
                                .get(account.account.provider.executable()),
                            &key,
                        );
                        let toggle = self.preview_row_toggle(account, key, included, &window.label);
                        usage_window_row(
                            window,
                            now,
                            account.usage_tone(window, now),
                            toggle,
                            self.settings.account_usage_display,
                        )
                    }));
                    if let Some(chart) = self
                        .account_ui
                        .forecasts
                        .accounts
                        .get(&account.id)
                        .and_then(|forecast| forecast.chart.clone())
                    {
                        rows.push(crate::ui_controls::usage_chart(chart, POPOVER_CHART_HEIGHT));
                    }
                    if let Some(weekly) = self
                        .account_ui
                        .forecasts
                        .accounts
                        .get(&account.id)
                        .and_then(|forecast| forecast.weekly.as_ref())
                    {
                        if self.account_ui.forecasts.history_unavailable
                            && matches!(
                                weekly.verdict,
                                cagents_ui_accounts::forecast::Verdict::Unknown { .. }
                            )
                        {
                            rows.push(
                                design::caption("Usage history isn't available from this device.")
                                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                                    .into(),
                            );
                        } else if let Some(words) =
                            forecast::verdict_words(weekly, unix_seconds(now) as u64)
                        {
                            let mut line = design::caption(words.line)
                                .wrapping(cosmic::iced::widget::text::Wrapping::Word);
                            if words.warning {
                                line =
                                    line.class(cosmic::theme::Text::Custom(design::warning_text));
                            }
                            rows.push(line.into());
                        }
                    }
                    if snapshot.windows.is_empty() {
                        rows.push(
                            if let Some(reason) = unread_limits(account.account.provider, snapshot)
                            {
                                design::caption(reason)
                                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                                    .into()
                            } else if account::reports_usage_limits(account.account.provider) {
                                design::caption("No usage limits are reported for this account.")
                                    .into()
                            } else {
                                // It has limits all the same; what is known is
                                // what its own check said, such as a login with
                                // no allowance at all.
                                let limited = snapshot.status == UsageStatus::Limited;
                                design::caption(snapshot.detail.clone().unwrap_or_else(|| {
                                    format!("{} does not report its usage limits.", account.name())
                                }))
                                .class(if limited {
                                    cosmic::theme::Text::Custom(design::warning_text)
                                } else {
                                    cosmic::theme::Text::Default
                                })
                                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                                .into()
                            },
                        );
                    }
                    if let Some(credits) = &snapshot.credits {
                        rows.push(
                            widget::row::with_children(vec![
                                self.preview_row_toggle(
                                    account,
                                    "credits".into(),
                                    preview_row_included(
                                        account.account.provider,
                                        snapshot,
                                        now,
                                        self.settings
                                            .usage_preview_rows
                                            .get(account.account.provider.executable()),
                                        "credits",
                                    ),
                                    "Extra usage",
                                ),
                                design::caption(credits.summary())
                                    .class(cosmic::theme::Text::Default)
                                    .into(),
                            ])
                            .into(),
                        );
                    }
                }
            },
        }
        if let Some(resets) = self.usage_reset_controls(account) {
            rows.push(resets.on_surface("popover").view());
        }
        // The figures keep themselves current, so the footer only says how
        // old they are and whether a check is under way; a failed check
        // offers the one way to ask again.
        let checking = account.schedule().in_flight(now) || account.queued.is_some();
        let mut footer: Vec<Element<'a, Message>> = Vec::new();
        if let Some(snapshot) = &account.usage().snapshot {
            let ago = crate::ui_controls::recorded_ms(snapshot.observed_at).map_or_else(
                || "at an unknown time".to_owned(),
                |at| {
                    crate::ui_controls::Calendar::at_unix_ms(now)
                        .recent(at)
                        .in_sentence()
                },
            );
            // How old the reading is says what the reader needs; a reading
            // shared by the daemon or another window is as good as this
            // window's own, so where it came from goes unsaid.
            let source = match snapshot.source {
                UsageSource::Probe | UsageSource::Cache => "",
                UsageSource::Live => " · from a running conversation",
                UsageSource::Recorded => " · as Omp recorded it",
            };
            let checking = if checking { " · checking…" } else { "" };
            let updated = format!("Updated {ago}{source}{checking}");
            footer.push(design::caption(updated).into());
        }
        if let Some(failure) = &account.usage().failure {
            footer.push(
                design::caption(format!("Last check failed: {failure}"))
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
            );
            // A failed check is retried by itself, backing off; this is for
            // the reader who has fixed what failed and wants it now.
            if !checking {
                footer.push(retry_failed_check(account, now));
            } else if account.usage().snapshot.is_none() {
                // With no figures there is no "Updated" line to say so.
                footer.push(design::caption("Checking again…").into());
            }
        }
        if !footer.is_empty() {
            rows.push(design::horizontal_rule());
            rows.push(
                widget::column::with_children(footer)
                    .spacing(space::XXS)
                    .into(),
            );
        }
        widget::column::with_children(rows)
            .spacing(spacing)
            .width(Length::Fill)
            .into()
    }

    fn preview_row_toggle<'a>(
        &self,
        account: &AccountState,
        key: String,
        included: bool,
        label: &str,
    ) -> Element<'a, Message> {
        let id = account.id.clone();
        crate::interaction::tooltip(
            crate::ui_controls::field::checkbox(included)
                .label(label.to_owned())
                .width(Length::Fill)
                .on_toggle(move |included| {
                    Message::AccountUi(Action::PreviewRow {
                        id: id.clone(),
                        key: key.clone(),
                        included,
                    })
                }),
            format!("Show {label} in the status bar"),
        )
    }

    fn account_header<'a>(
        &'a self,
        account: &'a AccountState,
        placement: Placement,
    ) -> Element<'a, Message> {
        let state = &self.account_ui;
        let mut title: Vec<Element<'a, Message>> = vec![design::heading(account.name()).into()];
        let several = state
            .of(account.account.provider)
            .filter(|other| other.usage().present)
            .count()
            > 1;
        // The header is where the card names its login: by the name the
        // reader gave it, else its address. A lone system account with
        // neither is just the provider.
        if several
            || !account.account.is_system()
            || account.email(&state.registry).is_some()
            || state.registry.label(&account.account).is_some()
        {
            title.push(crate::ui_controls::FadeText::caption(state.display_name(account)).into());
        }
        let mut identity: Vec<Element<'a, Message>> = vec![
            widget::icon(crate::ui_controls::provider_icon(account.account.provider))
                .size(design::ROW_ICON_SIZE)
                .into(),
            widget::column::with_children(title)
                .width(Length::Fill)
                .into(),
        ];
        if let Some(plan) = account.plan() {
            let tip = account.plan_tooltip().expect("plan is present");
            identity.push(crate::interaction::tooltip(
                crate::ui_controls::labelled(
                    crate::ui_controls::badge(plan, design::Tone::Themed(design::accent_color)),
                    tip.plain(),
                ),
                tip,
            ));
        }
        // Reserve the trailing actions before measuring any identity metadata.
        let mut items: Vec<Element<'a, Message>> = vec![
            widget::row::with_children(identity)
                .width(Length::Fill)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        ];
        if placement == Placement::Popover {
            items.push(
                crate::ui_controls::icon_button(Icon::PopOut, "Open in the Accounts pane")
                    .compact()
                    .on_press(Message::AccountUi(Action::OpenPane))
                    .into(),
            );
        }
        widget::row::with_children(items)
            .width(Length::Fill)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into()
    }

    /// The Accounts pane: every account, as a table grouped by provider.
    pub(super) fn accounts_pane(&self) -> Element<'_, Message> {
        table::view(self)
    }
}

fn missing_device_cli(provider: Provider, device: &str) -> String {
    format!("{} isn’t installed on {device}", probe::cli_name(provider))
}

fn browser_login_available() -> Result<(), String> {
    let path = crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    check_browser_login_host(&path)?;
    account::login::check_callback_port()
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
        ) if !probe::confirms_login(identity.as_ref(), snapshot.status) => Outcome::Failed(error),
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
/// has ended only if the daemon is still that session: a daemon started
/// since may not have restored it yet.
fn ended_on_host(
    watched: &[(uuid::Uuid, TerminalId, HostSessionProof)],
) -> Result<Vec<(uuid::Uuid, TerminalId)>, String> {
    let path = crate::terminal::ipc::daemon_socket_path().map_err(|error| error.to_string())?;
    let mut client =
        crate::control::ControlClient::connect(&path).map_err(|error| error.to_string())?;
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
                None => session == *proof,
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
        CloseOutcome::Active
        | CloseOutcome::Stale
        | CloseOutcome::SourceChanged
        | CloseOutcome::Kept(_) => {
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
fn retry_failed_check<'a>(account: &AccountState, now: Millis) -> Element<'a, Message> {
    crate::ui_controls::button::quiet("Try again")
        .on_press_maybe(
            account
                .schedule()
                .manual_ready(now)
                .then(|| Message::AccountUi(Action::Refresh(account.id.clone()))),
        )
        .disabled_reason("Checked moments ago")
        .into()
}

fn usage_window_row<'a>(
    window: &'a UsageWindow,
    now: Millis,
    tone: ChipTone,
    toggle: Element<'a, Message>,
    mode: AccountUsageDisplay,
) -> Element<'a, Message> {
    let figure = usage_figure(window.used, mode);
    let mut rows: Vec<Element<'a, Message>> = vec![
        widget::row::with_children(vec![
            toggle,
            design::caption(figure.text).class(tone.text_class()).into(),
        ])
        .align_y(Alignment::Center)
        .into(),
        crate::ui_controls::budget_bar(figure.fraction, tone.bar_tone()),
    ];
    if let Some(line) = reset_line(window, now) {
        rows.push(design::caption(line).into());
    }
    widget::column::with_children(rows)
        .spacing(space::XS)
        .into()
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
mod tests {
    use super::*;
    use crate::account::WindowKind;
    use crate::app::tests::context_inspector_test_app;

    const NOW: Millis = 1_790_000_000_000;

    #[test]
    fn hidden_explicit_account_policy_waits_for_the_authoritative_startup_read() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        store
            .update(|registry| {
                for provider in Account::PROVIDERS {
                    registry.set_default(&Account::system(provider));
                }
            })
            .unwrap();
        let mut app = context_inspector_test_app(false);
        app.account_ui = State::new(None, Some(store.clone()), None).into();
        app.settings.show_status_bar = false;
        app.refresh_ui.focused = true;
        assert!(!app.account_ui.registry_ready);
        assert!(
            app.account_ui.registry.automatic(Provider::Codex),
            "constructor policy is only a placeholder"
        );
        assert!(app.utility_card(&CardKind::Accounts).is_none());
        // These are the actual focus and tick scheduling paths. Their returned
        // provider/registry futures remain unpolled in this regression.
        drop(app.accounts_focus_changed(true, true));
        drop(app.update(Message::AccountUi(Action::Tick)));
        assert!(
            app.account_ui
                .accounts
                .iter()
                .all(|state| !state.schedule().in_flight(now_ms()) && state.queued.is_none())
        );
        let registry = store.load().unwrap();
        drop(
            app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
                generation: app.account_ui.discovery_generation,
                registry: Ok(registry.clone()),
                restored: Account::PROVIDERS
                    .into_iter()
                    .map(|provider| Restored {
                        id: Account::system(provider).id(),
                        present: true,
                        entry: None,
                    })
                    .collect(),
                catalogs: BTreeMap::new(),
                installed: BTreeMap::new(),
                provisional: false,
            })))),
        );
        assert!(app.account_ui.registry_ready);
        assert_eq!(app.account_ui.registry, registry);
        assert!(!app.accounts_surface_visible());
        drop(app.accounts_focus_changed(true, true));
        drop(app.update(Message::AccountUi(Action::Tick)));
        assert!(
            app.account_ui
                .accounts
                .iter()
                .all(|state| !state.schedule().in_flight(now_ms()) && state.queued.is_none())
        );
        let id = Account::system(Provider::Codex).id();
        drop(app.update(Message::AccountUi(Action::Refresh(id.clone()))));
        app.settle_discovery_for_test();
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .in_flight(now_ms()),
            "explicit refresh remains available under hidden explicit defaults"
        );
    }

    #[test]
    fn antigravity_automatic_usage_checks_need_a_visible_chat_and_an_enabled_cli() {
        for (show_chat, installed, enabled) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
            (true, true, true),
        ] {
            let mut app = context_inspector_test_app(false);
            app.settings.show_status_bar = false;
            app.refresh_ui.focused = true;
            app.account_ui
                .add_managed_fixture(Provider::Antigravity, 109);
            app.account_ui.registry_ready = true;
            for provider in [Provider::Claude, Provider::Codex] {
                app.account_ui
                    .registry
                    .set_default(&Account::system(provider));
            }
            app.account_ui
                .installed
                .insert(Provider::Antigravity, installed);
            app.settings
                .set_uses_provider(Provider::Antigravity, enabled);
            app.account_ui.set_turned_off(&app.settings);
            assert!(app.account_ui.registry.automatic(Provider::Antigravity));

            if show_chat {
                app.workspace.resize_viewport(1_600.0);
                let draft = app
                    .new_draft_session(Provider::Antigravity, "/fixture".into())
                    .unwrap();
                drop(app.insert_chat_card(draft, None, None));
                let card = app.workspace.focused().unwrap();
                assert_eq!(
                    app.workspace.visibility(card),
                    Some(VisibilityClass::Visible)
                );
            }

            drop(app.probe_accounts(Trigger::Focus));
            assert_eq!(
                app.account_ui.accounts.iter().any(|state| {
                    state.account.provider == Provider::Antigravity
                        && (state.probe.pending_for_test().is_some() || state.queued.is_some())
                }),
                show_chat && installed && enabled,
                "visible chat: {show_chat}, installed: {installed}, enabled: {enabled}"
            );
            assert!(
                app.account_ui
                    .accounts
                    .iter()
                    .filter(|state| state.account.provider != Provider::Antigravity)
                    .all(|state| state.probe.pending_for_test().is_none() && state.queued.is_none())
            );
        }
    }

    #[test]
    fn antigravity_limit_reports_only_probe_visible_enabled_accounts() {
        let provider = Provider::Antigravity;
        for (visible, installed, enabled) in [
            (true, true, true),
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let mut app = context_inspector_test_app(false);
            app.settings.show_status_bar = visible;
            app.settings.set_uses_provider(provider, enabled);
            app.account_ui.set_turned_off(&app.settings);
            app.account_ui.set_cli_for_test(provider, installed);
            app.refresh_ui.focused = true;
            let id = app.account_ui.add_managed_fixture(provider, 111);
            app.account_ui.registry_ready = true;
            let account = &app.account_ui.account(&id).unwrap().account;
            let session = crate::chat::fresh_session(
                provider,
                crate::model::TerminalId::new(),
                "/fixture".into(),
                account,
            )
            .unwrap();

            drop(app.account_limit_reported(provider, &session.launch.recipe));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state.probe.pending_for_test().is_some(),
                visible && installed && enabled
            );
            assert!(state.queued.is_none());
            assert!(state.limit_refresh_identity.is_none());
            assert!(state.limit_wake.is_none());
            assert!(
                app.account_ui
                    .pending_probe_for_test(&Account::system(provider).id())
                    .is_none()
            );

            if !visible {
                assert!(app.probe_account(&id, Trigger::Manual, now_ms()).is_some());
            }
        }
    }

    #[test]
    fn an_antigravity_limit_wake_rechecks_visibility_and_provider_availability() {
        let provider = Provider::Antigravity;
        for (visible, installed, enabled) in [
            (true, true, true),
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let mut app = context_inspector_test_app(false);
            app.settings.show_status_bar = true;
            app.account_ui.set_cli_for_test(provider, true);
            app.refresh_ui.focused = true;
            let id = app.account_ui.add_managed_fixture(provider, 112);
            app.account_ui.registry_ready = true;
            let account = &app.account_ui.account(&id).unwrap().account;
            let session = crate::chat::fresh_session(
                provider,
                crate::model::TerminalId::new(),
                "/fixture".into(),
                account,
            )
            .unwrap();
            let now = now_ms();
            let state = app.account_ui.account_mut(&id).unwrap();
            state.schedule_for_test().start(Trigger::Limit, now);
            state.schedule_for_test().succeed(now);
            drop(app.account_limit_reported(provider, &session.launch.recipe));

            let state = app.account_ui.account_mut(&id).unwrap();
            let (generation, _) = state.limit_wake.expect("the rejected account has a retry");
            let owner = state.owner;
            state
                .schedule_for_test()
                .start(Trigger::Limit, now - schedule::LIMIT_DEBOUNCE);
            state.schedule_for_test().succeed(now);
            app.settings.show_status_bar = visible;
            app.settings.set_uses_provider(provider, enabled);
            app.account_ui.set_turned_off(&app.settings);
            app.account_ui.set_cli_for_test(provider, installed);
            drop(app.update_account_ui(Action::LimitReady {
                id: id.clone(),
                owner,
                generation,
            }));

            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state.probe.pending_for_test().is_some(),
                visible && installed && enabled
            );
            assert!(state.queued.is_none());
            assert!(state.limit_refresh_identity.is_none());
            assert!(state.limit_wake.is_none());
        }
    }

    #[test]
    fn an_antigravity_probe_completion_drops_background_checks_after_the_surface_closes() {
        let mut app = context_inspector_test_app(false);
        let provider = Provider::Antigravity;
        app.settings.show_status_bar = true;
        app.settings.set_uses_provider(provider, true);
        app.refresh_ui.focused = true;
        app.account_ui.add_managed_fixture(provider, 110);
        app.account_ui.registry_ready = true;
        app.account_ui.set_cli_for_test(provider, true);

        drop(app.probe_accounts(Trigger::Focus));
        let ticket = app
            .account_ui
            .of(provider)
            .find_map(|state| state.probe.pending_for_test())
            .expect("one Antigravity account starts a probe");
        let queued = app
            .account_ui
            .of(provider)
            .find(|state| state.queued == Some(Trigger::Focus))
            .expect("the other account is queued while the provider is busy")
            .id
            .clone();

        app.settings.show_status_bar = false;
        drop(app.update(Message::AccountUi(Action::ProbeFinished(
            ticket.answered(Outcome::Busy, false),
        ))));
        let state = app.account_ui.account(&queued).unwrap();
        assert!(state.probe.pending_for_test().is_none() && state.queued.is_none());
    }

    #[test]
    fn a_successful_empty_registry_read_releases_normal_automatic_probes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        let mut app = context_inspector_test_app(false);
        app.account_ui = State::new(None, Some(store.clone()), None).into();
        app.settings.show_status_bar = false;
        app.refresh_ui.focused = true;
        let id = Account::system(Provider::Codex).id();
        let owner = app.account_ui.account(&id).unwrap().owner;
        drop(app.accounts_focus_changed(true, true));
        drop(app.update(Message::AccountUi(Action::Tick)));
        assert!(
            !app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .in_flight(now_ms())
        );
        // A genuinely absent private registry file is an authoritative default,
        // unlike the equal-valued in-memory constructor placeholder.
        let registry = store.load().unwrap();
        assert_eq!(registry, Registry::default());
        drop(
            app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
                generation: app.account_ui.discovery_generation,
                registry: Ok(registry),
                restored: Vec::new(),
                catalogs: BTreeMap::new(),
                installed: BTreeMap::new(),
                provisional: false,
            })))),
        );
        assert!(app.account_ui.registry_ready);
        assert_eq!(app.account_ui.account(&id).unwrap().owner, owner);
        assert!(
            app.account_ui
                .accounts
                .iter()
                .filter(|state| state.account.provider != Provider::Antigravity)
                .all(|state| state.schedule().in_flight(now_ms())),
            "eligible automatic accounts resume after policy admission"
        );
        let mut replaced = ProbeOwner::new(Account::system(Provider::Codex));
        let stale = replaced.start_for_test(Trigger::Manual, now_ms());
        drop(app.update(Message::AccountUi(Action::ProbeFinished(
            stale.answered(Outcome::Failed("stale owner".into()), false),
        ))));
        let account = app.account_ui.account(&id).unwrap();
        assert!(account.usage().failure.is_none());
        assert!(
            account.schedule().in_flight(now_ms()),
            "readiness does not relax stale-owner fencing"
        );
    }

    #[test]
    fn a_startup_read_finishing_after_newer_discovery_still_releases_probes() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path());
        let mut app = context_inspector_test_app(false);
        app.account_ui = State::new(None, Some(store.clone()), None).into();
        app.settings.show_status_bar = false;
        let startup = app.account_ui.discovery_generation;
        app.refresh_ui.focused = true;
        // Focus rediscovers before the startup read answers; that newer
        // discovery completes while registry policy is still unknown.
        drop(app.accounts_focus_changed(true, true));
        assert_ne!(app.account_ui.discovery_generation, startup);
        app.settle_discovery_for_test();
        assert!(
            app.account_ui
                .accounts
                .iter()
                .all(|state| !state.schedule().in_flight(now_ms()))
        );
        drop(
            app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
                generation: startup,
                registry: Ok(store.load().unwrap()),
                restored: Vec::new(),
                catalogs: BTreeMap::new(),
                installed: BTreeMap::new(),
                provisional: false,
            })))),
        );
        assert!(app.account_ui.registry_ready);
        assert!(
            app.account_ui
                .accounts
                .iter()
                .filter(|state| state.account.provider != Provider::Antigravity)
                .all(|state| state.schedule().in_flight(now_ms())),
            "the stale startup read still admits the probes discovery held back"
        );
    }

    #[test]
    fn failed_initial_registry_reads_stay_unready_until_a_successful_retry() {
        let mut app = context_inspector_test_app(false);
        app.account_ui = State::new(None, None, None).into();
        app.refresh_ui.focused = true;
        let id = Account::system(Provider::Claude).id();
        drop(app.update(Message::AccountUi(Action::RemoteLoaded(
            app.account_ui.discovery_generation,
            Err("device unavailable".into()),
        ))));
        assert!(!app.account_ui.registry_ready);
        drop(
            app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
                generation: app.account_ui.discovery_generation,
                registry: Err("registry unreadable".into()),
                restored: Vec::new(),
                catalogs: BTreeMap::new(),
                installed: BTreeMap::new(),
                provisional: false,
            })))),
        );
        assert!(!app.account_ui.registry_ready);
        let notices: Vec<_> = app
            .notices
            .recent()
            .filter(|entry| {
                entry.notice.message == "Your added accounts could not be read: registry unreadable"
            })
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].notice.severity, NoticeSeverity::Error);
        assert_eq!(notices[0].repeats, 1);
        assert!(app.status.is_none(), "the reducer drains the write channel");
        drop(app.accounts_focus_changed(true, true));
        drop(app.update(Message::AccountUi(Action::Tick)));
        drop(app.update(Message::AccountUi(Action::Popover(Some(id.clone())))));
        assert!(
            app.account_ui
                .accounts
                .iter()
                .all(|state| !state.schedule().in_flight(now_ms()) && state.queued.is_none())
        );
        drop(app.update(Message::AccountUi(Action::Refresh(id.clone()))));
        app.settle_discovery_for_test();
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .in_flight(now_ms()),
            "an explicit manual request does not silently admit default policy"
        );
        assert!(!app.account_ui.registry_ready);
        let count = app.account_ui.accounts.len();
        drop(app.update(Message::AccountUi(Action::RegistryLoaded(Err(
            "still unreadable".into(),
        )))));
        assert!(!app.account_ui.registry_ready);
        drop(app.update(Message::AccountUi(Action::RegistryLoaded(Ok(
            Registry::default(),
        )))));
        assert_eq!(app.account_ui.accounts.len(), count);
        assert!(app.account_ui.registry_ready);
        let other = Account::system(Provider::Codex).id();
        assert!(
            app.account_ui
                .account(&other)
                .unwrap()
                .schedule()
                .in_flight(now_ms()),
            "a successful retry admits eligible probes even with unchanged account count"
        );
    }

    #[test]
    fn an_explicit_login_can_finish_while_unrelated_initial_probes_wait() {
        let mut app = context_inspector_test_app(false);
        app.account_ui = State::new(None, None, None).into();
        app.refresh_ui.focused = true;
        let id = Account::system(Provider::Codex).id();
        let other = Account::system(Provider::Claude).id();
        let before = app.account_ui.probe_owner(&id).unwrap();
        let stale = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        // Real existing-account login admission; the terminal task is unpolled.
        drop(app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into())));
        let state = app.account_ui.account(&id).unwrap();
        let owner = state.owner;
        assert_ne!(owner, before);
        assert!(state.sign_in_terminal.is_some());
        assert!(
            !state.probe.profile_pending(),
            "Codex login does not enter Claude profile verification"
        );
        assert!(state.schedule().awaiting_login(now_ms()));
        drop(app.accounts_focus_changed(true, true));
        drop(app.update(Message::AccountUi(Action::Tick)));
        assert!(!app.account_ui.registry_ready);
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .in_flight(now_ms())
        );
        let unrelated = app.account_ui.account(&other).unwrap();
        assert!(!unrelated.schedule().in_flight(now_ms()) && unrelated.queued.is_none());
        let ticket = app
            .account_ui
            .pending_probe_for_test(&id)
            .expect("the explicit sign-in admitted this probe");
        drop(app.update(Message::AccountUi(Action::ProbeFinished(
            stale.answered(Outcome::Failed("stale pre-login reply".into()), false),
        ))));
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .awaiting_login(now_ms())
        );
        drop(
            app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                Outcome::Answered {
                    catalog: None,
                    identity: Some(Identity {
                        email: Some("signed-in@example.com".into()),
                        ..Identity::default()
                    }),
                    snapshot: Box::new(UsageSnapshot::state(
                        UsageStatus::Ok,
                        "signed in",
                        now_ms(),
                    )),
                },
                false,
            )))),
        );
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.sign_in_terminal.is_none());
        assert!(
            !state.probe.profile_pending(),
            "Codex completion keeps its existing sign-in lifecycle"
        );
        assert!(!state.schedule().awaiting_login(now_ms()));
        assert_eq!(
            state.usage().identity.as_ref().unwrap().email.as_deref(),
            Some("signed-in@example.com")
        );
        assert!(
            !app.account_ui.registry_ready,
            "explicit intent never promotes unknown registry policy"
        );
        drop(app.accounts_focus_changed(true, true));
        drop(app.update(Message::AccountUi(Action::Tick)));
        assert!(
            app.account_ui
                .accounts
                .iter()
                .all(|state| !state.schedule().in_flight(now_ms()) && state.queued.is_none())
        );
    }

    #[test]
    fn provider_status_does_not_treat_retained_signed_out_identity_as_available() {
        for provider in [Provider::Claude, Provider::Codex] {
            let mut state = State::new(None, None, None);
            state.installed.insert(provider, true);
            let system = Account::system(provider).id();
            let account = state.account_mut(&system).unwrap();
            account.usage_for_test().identity = Some(Identity {
                email: Some("retained@example.com".into()),
                ..Identity::default()
            });
            account.usage_for_test().snapshot =
                Some(UsageSnapshot::state(UsageStatus::NeedsLogin, "", NOW));
            assert_eq!(state.provider_status(provider), "Sign in again");
            assert_eq!(
                state
                    .account(&system)
                    .unwrap()
                    .usage()
                    .identity
                    .as_ref()
                    .unwrap()
                    .email
                    .as_deref(),
                Some("retained@example.com")
            );

            let managed = state.add_managed_fixture(provider, 910);
            let account = state.account_mut(&managed).unwrap();
            account.usage_for_test().identity = Some(Identity::default());
            account.usage_for_test().snapshot =
                Some(UsageSnapshot::state(UsageStatus::Ok, "", NOW));
            assert_eq!(state.provider_status(provider), "Account available");

            state.installed.insert(provider, false);
            assert_eq!(state.provider_status(provider), "CLI not found on PATH");
        }
    }

    #[test]
    fn automatic_defaults_use_a_fresh_signed_in_plan_and_explicit_defaults_pin() {
        let mut app = context_inspector_test_app(false);
        let system = Account::system(Provider::Codex);
        let managed = app.account_ui.add_managed_fixture(Provider::Codex, 101);
        let now = now_ms();
        app.account_ui
            .account_mut(&system.id())
            .unwrap()
            .usage_for_test()
            .snapshot = Some(UsageSnapshot::state(
            UsageStatus::NeedsLogin,
            "signed out",
            now,
        ));
        app.account_ui
            .account_mut(&managed)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(account::codex::parse_rate_limits(
            &serde_json::json!({"ordinaryUsageAllowed": true}),
            now,
        ));
        assert_eq!(app.default_account(Provider::Codex).id(), managed);
        app.account_ui
            .account_mut(&system.id())
            .unwrap()
            .usage_for_test()
            .snapshot = Some(UsageSnapshot::state(
            UsageStatus::Unavailable,
            "Codex has not been set up",
            now,
        ));
        assert_eq!(app.default_account(Provider::Codex).id(), managed);
        app.account_ui.registry.set_default(&system);
        assert_eq!(app.default_account(Provider::Codex), system);
        app.account_ui.registry.set_automatic(Provider::Codex);
        app.account_ui
            .account_mut(&managed)
            .unwrap()
            .usage_for_test()
            .snapshot
            .as_mut()
            .unwrap()
            .observed_at = now - schedule::DISPLAY_STALE_AFTER - 1;
        assert_eq!(app.default_account(Provider::Codex), system);
    }

    /// The status bar reports the account new conversations use: in
    /// Automatic mode, the signed-in plan they switch to while the default
    /// is signed out; once an account is pinned, that one, whatever it says.
    #[test]
    fn the_status_bar_reports_the_account_new_work_uses() {
        let mut app = context_inspector_test_app(false);
        let system = Account::system(Provider::Codex);
        let managed = app.account_ui.add_managed_fixture(Provider::Codex, 102);
        app.account_ui
            .account_mut(&system.id())
            .unwrap()
            .usage_for_test()
            .present = true;
        let now = now_ms();
        let lead = |app: &Cagents| {
            let (lead, others) = app.chip_lead(Provider::Codex).unwrap();
            (lead.id.clone(), others)
        };
        // Neither has reported yet: the default leads as itself.
        assert_eq!(lead(&app), (system.id(), 1));
        app.account_ui
            .account_mut(&system.id())
            .unwrap()
            .usage_for_test()
            .snapshot = Some(UsageSnapshot::state(
            UsageStatus::NeedsLogin,
            "signed out",
            now,
        ));
        assert_eq!(lead(&app), (system.id(), 1));
        app.account_ui
            .account_mut(&managed)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(account::codex::parse_rate_limits(
            &serde_json::json!({"ordinaryUsageAllowed": true}),
            now,
        ));
        assert_eq!(lead(&app), (managed.clone(), 1));
        app.account_ui.registry.set_default(&system);
        assert_eq!(lead(&app), (system.id(), 1));
    }

    #[test]
    fn device_system_home_is_preserved_in_defaults_and_resuming() {
        let mut app = context_inspector_test_app(false);
        app.account_ui
            .remote_system_homes
            .insert(Provider::Codex, "/device/home/.codex".into());
        app.account_ui.sync_accounts();
        let account = app.default_account(Provider::Codex);
        assert!(account.is_system());
        assert_eq!(account.id(), Account::system(Provider::Codex).id());
        assert_eq!(
            account.resolved_home().unwrap(),
            PathBuf::from("/device/home/.codex")
        );
        let resumed = app
            .resume_catalog_accounts()
            .into_iter()
            .find(|account| account.provider == Provider::Codex && account.is_system())
            .unwrap();
        assert_eq!(resumed.resolved_home(), account.resolved_home());
    }

    #[test]
    fn provider_installation_probe_includes_omp_without_any_registered_accounts() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(Provider::Omp.executable());
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let installations = probe::provider_installations(Some(directory.path().as_os_str()));
        assert_eq!(installations.len(), Provider::ALL.len());
        assert_eq!(installations.get(&Provider::Omp), Some(&true));
        assert_eq!(installations.get(&Provider::Claude), Some(&false));
        assert_eq!(installations.get(&Provider::Codex), Some(&false));
        assert_eq!(installations.get(&Provider::Muse), Some(&false));
        let upstream = directory.path().join("muse-upstream");
        std::fs::write(&upstream, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&upstream, std::fs::Permissions::from_mode(0o700)).unwrap();
        let installations = probe::provider_installations(Some(directory.path().as_os_str()));
        assert_eq!(installations.get(&Provider::Muse), Some(&true));
    }

    #[test]
    fn browser_login_preflight_allows_normal_startup_after_a_stale_socket() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("daemon.sock");
        assert!(check_browser_login_host(&path).is_ok());
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        crate::daemon::shut_down_test_listener(listener);
        assert!(path.exists());
        assert!(check_browser_login_host(&path).is_ok());
    }

    fn state_with(snapshot: Option<UsageSnapshot>) -> AccountState {
        let mut state = AccountState::new(Account::system(Provider::Claude));
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot = snapshot;
        state
    }

    fn window(used: f32, resets_at: Option<i64>) -> UsageWindow {
        UsageWindow {
            key: "session".into(),
            kind: WindowKind::Session,
            label: "Session".into(),
            used,
            resets_at,
            span_secs: Some(5 * 3_600),
            binding: false,
        }
    }

    fn snapshot(windows: Vec<UsageWindow>, observed_at: Millis) -> UsageSnapshot {
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", observed_at);
        snapshot.detail = None;
        snapshot.windows = windows;
        snapshot.refresh_status(false, false);
        snapshot
    }

    #[test]
    fn usage_preview_defaults_follow_the_headline_and_explicit_rows_keep_identity() {
        let mut weekly = window(0.7, None);
        weekly.key = "seven_day".into();
        weekly.label = "Weekly".into();
        weekly.kind = WindowKind::Weekly;
        let mut fable = window(0.95, None);
        fable.key = "seven_day_fable".into();
        fable.label = "Fable".into();
        fable.kind = WindowKind::Scoped;
        let state = state_with(Some(snapshot(vec![window(0.1, None), weekly, fable], NOW)));
        let usage = state.usage().snapshot.as_ref().unwrap();
        let claude = Provider::Claude;
        assert!(preview_row_included(
            claude,
            usage,
            NOW,
            None,
            "window:seven_day"
        ));
        assert!(!preview_row_included(
            claude,
            usage,
            NOW,
            None,
            "window:seven_day_fable"
        ));
        assert_eq!(
            preview_chips(&state, "Claude", NOW, None, AccountUsageDisplay::Left),
            vec![chip(&state, "Claude", NOW, AccountUsageDisplay::Left)]
        );
        let selected = vec![
            "window:session".into(),
            "window:seven_day".into(),
            "window:seven_day_fable".into(),
        ];
        let chips = preview_chips(
            &state,
            "Claude",
            NOW,
            Some(&selected),
            AccountUsageDisplay::Left,
        );
        assert_eq!(chips.len(), 3);
        assert!(chips[0].text.starts_with("Session:"));
        assert!(chips[1].text.starts_with("Weekly:"));
        assert!(chips[2].text.starts_with("Fable:"));
        let empty = Vec::new();
        assert!(
            preview_chips(
                &state,
                "Claude",
                NOW,
                Some(&empty),
                AccountUsageDisplay::Left
            )
            .is_empty()
        );
        assert!(!preview_row_included(
            claude,
            usage,
            NOW,
            Some(&empty),
            "window:seven_day"
        ));
    }

    /// A selection the account no longer reports - a Fable window saved
    /// under a key since renamed, say - keeps the account's headline in the
    /// bar, in its usual tone, and the tooltip says what is missing.
    #[test]
    fn an_unreported_selection_falls_back_to_the_headline() {
        let mut weekly = window(0.84, Some(unix_seconds(NOW) + 2 * 86_400));
        weekly.key = "weekly_all".into();
        weekly.label = "Weekly".into();
        weekly.kind = WindowKind::Weekly;
        let state = state_with(Some(snapshot(vec![window(0.2, None), weekly], NOW)));
        let selected = vec!["window:weekly_overage".to_owned()];
        let chips = preview_chips(
            &state,
            "Claude",
            NOW,
            Some(&selected),
            AccountUsageDisplay::Left,
        );
        assert_eq!(chips.len(), 1);
        let headline = chip(&state, "Claude", NOW, AccountUsageDisplay::Left);
        assert_eq!(chips[0].text, format!("Weekly: {}", headline.text));
        assert_eq!(chips[0].tone, headline.tone);
        assert_eq!(chips[0].usage_fraction, headline.usage_fraction);
        assert!(
            chips[0]
                .tooltip
                .plain()
                .ends_with("\nWeekly overage is not reported for this account"),
            "{}",
            chips[0].tooltip.plain()
        );

        // A reported selection stays as chosen; only what is missing is named.
        let selected = vec![
            "window:session".to_owned(),
            "window:weekly_scoped:Opus".to_owned(),
            "credits".to_owned(),
        ];
        let chips = preview_chips(
            &state,
            "Claude",
            NOW,
            Some(&selected),
            AccountUsageDisplay::Left,
        );
        assert_eq!(chips.len(), 1);
        assert!(chips[0].text.starts_with("Session:"), "{}", chips[0].text);
        assert!(
            chips[0]
                .tooltip
                .plain()
                .ends_with("\nWeekly · Opus, Extra usage are not reported for this account"),
            "{}",
            chips[0].tooltip.plain()
        );

        // A versioned Fable scope is the window a live report keys `Fable`.
        let mut fable = window(0.5, None);
        fable.key = "weekly_scoped:Fable 5.1".into();
        fable.label = "Weekly · Fable 5.1".into();
        fable.kind = WindowKind::Scoped;
        let state = state_with(Some(snapshot(vec![window(0.2, None), fable], NOW)));
        let selected = vec!["window:weekly_scoped:Fable".to_owned()];
        let chips = preview_chips(
            &state,
            "Claude",
            NOW,
            Some(&selected),
            AccountUsageDisplay::Left,
        );
        assert_eq!(chips.len(), 1);
        assert!(chips[0].text.starts_with("Weekly · Fable 5.1:"));
        assert!(!chips[0].tooltip.plain().contains("not reported"));
    }

    #[test]
    fn usage_preview_selection_does_not_hide_sign_in_or_unavailable_states() {
        let empty = Vec::new();
        let state = state_with(Some(UsageSnapshot::state(UsageStatus::NeedsLogin, "", NOW)));
        assert_eq!(
            preview_chips(
                &state,
                "Claude",
                NOW,
                Some(&empty),
                AccountUsageDisplay::Left
            )[0]
            .text,
            "Sign in"
        );
        let state = state_with(Some(UsageSnapshot::state(
            UsageStatus::Unavailable,
            "",
            NOW,
        )));
        assert_eq!(
            preview_chips(
                &state,
                "Claude",
                NOW,
                Some(&empty),
                AccountUsageDisplay::Left
            )[0]
            .text,
            "Unavailable"
        );
    }

    #[test]
    fn usage_figures_round_toward_caution_and_match_their_gauges() {
        for (used, left_percent, used_percent) in [
            (0.43, 57, 43),
            (0.424, 57, 43),
            (0.0, 100, 0),
            (1.0, 0, 100),
            (1.3, 0, 130),
            (1.304, 0, 131),
            (-0.1, 100, 0),
            (0.001, 99, 1),
        ] {
            for (mode, percent, suffix) in [
                (AccountUsageDisplay::Left, left_percent, "left"),
                (AccountUsageDisplay::Used, used_percent, "used"),
            ] {
                let figure = usage_figure(used, mode);
                assert_eq!(figure.text, format!("{percent}% {suffix}"));
                assert_eq!(figure.fraction, percent as f32 / 100.0);
            }
        }
    }

    #[test]
    fn account_rings_match_both_usage_modes_without_changing_tones() {
        for (used, left_percent, used_percent, tone) in [
            (1.0, 0, 100, ChipTone::Exhausted),
            (0.63, 37, 63, ChipTone::Current),
            (0.01, 99, 1, ChipTone::Current),
            (0.37, 63, 37, ChipTone::Current),
            (0.99, 1, 99, ChipTone::Exhausted),
            (0.9, 10, 90, ChipTone::Low),
            (0.999, 0, 100, ChipTone::Exhausted),
            (0.424, 57, 43, ChipTone::Current),
            (0.001, 99, 1, ChipTone::Current),
            (0.0, 100, 0, ChipTone::Current),
            (1.3, 0, 130, ChipTone::Exhausted),
        ] {
            let state = state_with(Some(snapshot(vec![window(used, None)], NOW)));
            for (mode, percent, suffix) in [
                (AccountUsageDisplay::Left, left_percent, "left"),
                (AccountUsageDisplay::Used, used_percent, "used"),
            ] {
                let summary = chip(&state, "Claude", NOW, mode);
                assert_eq!(summary.text, format!("{percent}% {suffix}"));
                assert_eq!(summary.usage_fraction, Some(percent as f32 / 100.0));
                assert_eq!(summary.tone, tone);
                assert!(
                    summary
                        .tooltip
                        .plain()
                        .contains(&format!("Session: {percent}% {suffix}"))
                );
                let previews = preview_chips(
                    &state,
                    "Claude",
                    NOW,
                    Some(&vec![preview_window_key(
                        Provider::Claude,
                        &state.usage().snapshot.as_ref().unwrap().windows[0],
                    )]),
                    mode,
                );
                assert_eq!(previews[0].usage_fraction, summary.usage_fraction);
                assert_eq!(previews[0].text, format!("Session: {percent}% {suffix}"));
            }
        }
    }

    #[test]
    fn composer_account_rings_match_both_usage_modes_and_tones() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.now_ms = NOW;
        let id = app.account_ui.add_managed_fixture(Provider::Codex, 2736);
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/w"),
            environment: BTreeMap::new(),
        };
        for (used, left_percent, used_percent, status, tone) in [
            (1.0, 0, 100, UsageStatus::Ok, ChipTone::Exhausted),
            (0.9, 10, 90, UsageStatus::Ok, ChipTone::Low),
            (0.63, 37, 63, UsageStatus::Ok, ChipTone::Current),
            (0.01, 99, 1, UsageStatus::Ok, ChipTone::Current),
            (0.0, 100, 0, UsageStatus::Ok, ChipTone::Current),
            (1.3, 0, 130, UsageStatus::Ok, ChipTone::Exhausted),
            (0.5, 50, 50, UsageStatus::Warning, ChipTone::Low),
            (0.5, 50, 50, UsageStatus::Limited, ChipTone::Exhausted),
        ] {
            let mut weekly = window(used, None);
            weekly.kind = WindowKind::Weekly;
            weekly.key = "weekly".into();
            // The window with the least left leads, here the weekly one.
            let mut reading = snapshot(vec![window(0.0, None), weekly], NOW);
            reading.status = status;
            app.account_ui
                .account_mut(&id)
                .unwrap()
                .usage_for_test()
                .snapshot = Some(reading);
            for (mode, percent, suffix) in [
                (AccountUsageDisplay::Left, left_percent, "left"),
                (AccountUsageDisplay::Used, used_percent, "used"),
            ] {
                app.settings.account_usage_display = mode;
                let accounts = app.chat_accounts(Provider::Codex, &recipe).unwrap();
                let choice = accounts
                    .choices
                    .iter()
                    .find(|choice| *choice.id == id)
                    .unwrap();
                assert!(choice.detail.contains(&format!("{percent}% {suffix}")));
                assert_eq!(choice.usage_fraction, Some(percent as f32 / 100.0));
                assert_eq!(choice.tone, tone);
            }
        }
    }

    #[test]
    fn composer_account_tones_do_not_warn_on_stale_failed_or_unknown_usage() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.now_ms = NOW;
        let id = app.account_ui.add_managed_fixture(Provider::Codex, 2770);
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/w"),
            environment: BTreeMap::new(),
        };
        let current = snapshot(vec![window(1.0, None)], NOW);
        let old = snapshot(
            vec![window(1.0, None)],
            NOW - schedule::DISPLAY_STALE_AFTER - 1,
        );
        let reset = snapshot(vec![window(1.0, Some(unix_seconds(NOW) - 1))], NOW - 2_000);
        let mut unavailable = current.clone();
        unavailable.status = UsageStatus::Unavailable;
        for (reading, failure, has_ring) in [
            (Some(old), None, true),
            (Some(reset), None, true),
            (Some(current), Some("Check failed".into()), true),
            (Some(unavailable), None, false),
            (None, None, false),
        ] {
            let account = app.account_ui.account_mut(&id).unwrap();
            account.usage_for_test().snapshot = reading;
            account.usage_for_test().failure = failure;
            for mode in [AccountUsageDisplay::Left, AccountUsageDisplay::Used] {
                app.settings.account_usage_display = mode;
                let accounts = app.chat_accounts(Provider::Codex, &recipe).unwrap();
                let choice = accounts
                    .choices
                    .iter()
                    .find(|choice| *choice.id == id)
                    .unwrap();
                assert_eq!(choice.tone, ChipTone::Stale);
                assert_eq!(choice.usage_fraction.is_some(), has_ring);
            }
        }
    }

    #[test]
    fn used_mode_formats_model_limits_and_multiple_previews_consistently() {
        let mut weekly = window(0.63, None);
        weekly.kind = WindowKind::Weekly;
        weekly.key = "weekly".into();
        weekly.label = "Weekly".into();
        let mut scoped = window(0.99, None);
        scoped.kind = WindowKind::Scoped;
        scoped.key = "model".into();
        scoped.label = "Model".into();
        scoped.binding = true;
        let state = state_with(Some(snapshot(vec![weekly, scoped], NOW)));
        let summary = chip(&state, "Claude", NOW, AccountUsageDisplay::Used);
        assert_eq!(summary.text, "63% used");
        assert_eq!(summary.usage_fraction, Some(0.63));
        assert!(summary.tooltip.plain().contains("Weekly: 63% used"));
        assert!(summary.tooltip.plain().contains("Model: 99% used"));
        assert!(!summary.tooltip.plain().contains("% left"));
        let previews = preview_chips(
            &state,
            "Claude",
            NOW,
            Some(&vec!["window:weekly".into(), "window:model".into()]),
            AccountUsageDisplay::Used,
        );
        assert_eq!(previews[0].text, "Weekly: 63% used");
        assert_eq!(previews[0].usage_fraction, Some(0.63));
        assert_eq!(previews[1].text, "Model: 99% used");
        assert_eq!(previews[1].usage_fraction, Some(0.99));
    }

    #[test]
    fn a_current_chip_states_what_is_left_and_when_it_resets() {
        let reset = unix_seconds(NOW) + 2 * 3_600 + 14 * 60;
        let chip = chip(
            &state_with(Some(snapshot(vec![window(0.38, Some(reset))], NOW))),
            "Claude",
            NOW,
            AccountUsageDisplay::Left,
        );
        assert_eq!(chip.text, "62% left · 2h 14m");
        assert_eq!(chip.usage_fraction, Some(0.62));
        assert_eq!(chip.tone, ChipTone::Current);
        assert!(chip.tooltip.plain().contains("Session: 62% left"));
        assert_eq!(
            reset_countdown(&window(0.38, Some(reset)), NOW).as_deref(),
            Some("2h 14m")
        );
    }

    /// The footer's ring leads with the account-wide window the account has
    /// least of, even where the provider marked another window binding or
    /// marked none at all (#3634).
    #[test]
    fn the_account_gauge_leads_with_the_least_left_whatever_is_marked_binding() {
        let now = unix_seconds(NOW);
        let mut session = window(0.2, Some(now + 3_600));
        session.binding = true;
        let mut weekly = window(0.99, Some(now + 2 * 86_400));
        weekly.key = "seven_day".into();
        weekly.kind = WindowKind::Weekly;
        weekly.label = "Weekly".into();
        let mut fable = window(1.0, Some(now + 2 * 86_400));
        fable.key = "seven_day_fable".into();
        fable.kind = WindowKind::Scoped;
        fable.label = "Fable".into();
        let state = state_with(Some(snapshot(vec![session, weekly, fable], NOW)));
        for (mode, fraction, figure) in [
            (AccountUsageDisplay::Left, 0.01, "1% left"),
            (AccountUsageDisplay::Used, 0.99, "99% used"),
        ] {
            let gauge = account_gauge(&state, NOW, mode).expect("current figures have a gauge");
            // One model's allowance running out is listed, not led with.
            assert_eq!(gauge.label, format!("Weekly usage: {figure}"));
            assert_eq!(gauge.fraction, fraction);
            assert_eq!(gauge.tone, ChipTone::Exhausted);
            let text = gauge.text();
            let lines: Vec<&str> = text.lines().collect();
            assert!(
                lines[0].starts_with(&format!("Weekly: {figure}, resets ")),
                "{lines:?}"
            );
            assert!(lines[1].starts_with("Session: "), "{lines:?}");
            assert!(lines[2].starts_with("Fable: "), "{lines:?}");
        }
    }

    /// A window whose reset passed since its figures were read has been
    /// refilled: its old figure neither leads nor reads as current (#3635).
    #[test]
    fn the_account_gauge_does_not_present_a_refilled_window_as_current() {
        let now = unix_seconds(NOW);
        let observed = NOW - 120_000;
        let mut weekly = window(0.98, Some(now - 60));
        weekly.key = "seven_day".into();
        weekly.kind = WindowKind::Weekly;
        weekly.label = "Weekly".into();
        let state = state_with(Some(snapshot(
            vec![window(0.3, Some(now + 3_600)), weekly],
            observed,
        )));
        let gauge = account_gauge(&state, NOW, AccountUsageDisplay::Left).unwrap();
        assert_eq!(gauge.label, "Session usage: 70% left");
        // The limit was the refilled week's, so it no longer colours the ring.
        assert_eq!(gauge.tone, ChipTone::Current);
        assert!(
            gauge
                .text()
                .contains("Weekly: Refilled, since the last check"),
            "{}",
            gauge.text()
        );

        // With every window refilled there is no current figure, but the
        // ring stays, as full and out of date, rather than vanishing.
        let mut all = state;
        all.usage_for_test()
            .snapshot
            .as_mut()
            .unwrap()
            .windows
            .remove(0);
        let gauge = account_gauge(&all, NOW, AccountUsageDisplay::Left).unwrap();
        assert_eq!(gauge.label, "Usage refilled since last checked");
        assert_eq!(gauge.fraction, 1.0);
        assert_eq!(gauge.tone, ChipTone::Stale);
    }

    /// A provider that says the account can't be used is believed, figures
    /// or not, as the status bar's chip believes it; and figures that are
    /// out of date say so to a reader who hears the ring.
    #[test]
    fn the_account_gauge_says_when_it_is_limited_or_out_of_date() {
        let now = unix_seconds(NOW);
        let mut usage = snapshot(vec![window(0.3, Some(now + 3_600))], NOW);
        usage.ordinary_usage_allowed = Some(false);
        let gauge =
            account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
        assert_eq!(gauge.tone, ChipTone::Exhausted);
        assert_eq!(gauge.label, "Limited, Session usage: 70% left");
        assert!(
            gauge
                .text()
                .contains("This account can't be used until a limit resets."),
            "{}",
            gauge.text()
        );

        // The exhausted weekly window refilled, so it can explain why the
        // provider's earlier denial no longer applies.
        let mut weekly = window(1.0, Some(now - 60));
        weekly.kind = WindowKind::Weekly;
        weekly.label = "Weekly".into();
        let mut usage = snapshot(vec![window(0.3, Some(now + 3_600)), weekly], NOW - 120_000);
        usage.ordinary_usage_allowed = Some(false);
        let gauge =
            account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
        assert_ne!(gauge.tone, ChipTone::Exhausted);
        assert!(!gauge.label.starts_with("Limited"), "{}", gauge.label);

        let mut usage = snapshot(vec![], NOW);
        usage.status = UsageStatus::Limited;
        let gauge =
            account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Used).unwrap();
        assert_eq!((gauge.label.as_str(), gauge.fraction), ("Limited", 1.0));
        assert_eq!(gauge.tone, ChipTone::Exhausted);

        let observed = NOW - schedule::DISPLAY_STALE_AFTER - 1;
        let usage = snapshot(vec![window(0.3, Some(now + 3_600))], observed);
        let gauge =
            account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
        assert_eq!(gauge.tone, ChipTone::Stale);
        assert_eq!(gauge.label, "Session usage: 70% left, not current");
        assert!(gauge.text().contains("\nUpdated "), "{}", gauge.text());
    }

    #[test]
    fn the_account_gauge_lists_available_limit_resets_and_needs_figures() {
        let now = unix_seconds(NOW);
        let mut usage = snapshot(vec![window(0.5, Some(now + 3_600))], NOW);
        usage.resets = vec![account::resets::UsageReset {
            id: "grant".into(),
            kind: account::resets::ResetKind::Granted,
            scopes: vec![account::resets::ResetScope::AccountWeekly],
            available_count: 2,
            expires_at: None,
            usable: true,
            unused_limit_hold: None,
            restriction: None,
            claude_usage: None,
        }];
        let gauge =
            account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
        assert!(
            gauge.text().lines().any(|line| line == "Weekly resets: 2"),
            "{}",
            gauge.text()
        );
        assert_eq!(
            account_gauge(&state_with(None), NOW, AccountUsageDisplay::Left),
            None
        );
        let signed_out = UsageSnapshot::state(UsageStatus::NeedsLogin, "signed out", NOW);
        assert_eq!(
            account_gauge(
                &state_with(Some(signed_out)),
                NOW,
                AccountUsageDisplay::Left
            ),
            None
        );
    }

    #[test]
    fn the_account_gauge_says_why_a_reset_cannot_be_spent_and_when_it_expires() {
        let now = unix_seconds(NOW);
        let mut usage = snapshot(vec![window(0.5, Some(now + 3_600))], NOW);
        let paused = account::resets::UsageReset {
            id: "paused".into(),
            kind: account::resets::ResetKind::Granted,
            scopes: vec![account::resets::ResetScope::AccountWeekly],
            available_count: 1,
            expires_at: Some(now + 7200),
            usable: false,
            unused_limit_hold: None,
            restriction: Some(account::resets::ResetRestriction::Paused),
            claude_usage: None,
        };
        let held = account::resets::UsageReset {
            id: "held".into(),
            scopes: vec![account::resets::ResetScope::Model("Fable".into())],
            available_count: 2,
            expires_at: None,
            unused_limit_hold: Some(account::resets::UnusedLimitHold::Held),
            restriction: None,
            ..paused.clone()
        };
        usage.resets = vec![paused, held];
        let gauge =
            account_gauge(&state_with(Some(usage)), NOW, AccountUsageDisplay::Left).unwrap();
        let text = gauge.text();
        assert!(
            text.lines()
                .any(|line| line.starts_with("Weekly reset: 1, paused by Claude · expires ")),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|line| line == "Fable resets: 2, nothing to refill yet"),
            "{text}"
        );
    }

    /// The footer's ring, the status bar's chip, the composer's picker rows
    /// and the status bar's switcher rows all lead with the window that has
    /// the least left, whichever kind it is and whichever the provider marks
    /// as binding, so one account never shows two figures at once.
    #[test]
    fn every_summary_of_an_account_leads_with_its_least_left_window() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.now_ms = NOW;
        let id = app.account_ui.add_managed_fixture(Provider::Codex, 3710);
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/w"),
            environment: BTreeMap::new(),
        };
        let now = unix_seconds(NOW);
        for (session_used, weekly_used, lead, left, reset) in [
            (0.95, 0.2, "Session", 5, "2h 14m"),
            (0.03, 0.9, "Weekly", 10, "5d"),
        ] {
            let session = window(session_used, Some(now + 2 * 3_600 + 14 * 60));
            let mut weekly = window(weekly_used, Some(now + 5 * 86_400));
            weekly.key = "weekly".into();
            weekly.kind = WindowKind::Weekly;
            weekly.label = "Weekly".into();
            // The provider's mark names the other window: it does not lead.
            weekly.binding = lead == "Session";
            app.account_ui
                .account_mut(&id)
                .unwrap()
                .usage_for_test()
                .snapshot = Some(snapshot(vec![session, weekly], NOW));
            let account = app.account_ui.account(&id).unwrap();
            let fraction = Some(left as f32 / 100.0);

            let ring = account_gauge(account, NOW, AccountUsageDisplay::Left).unwrap();
            assert_eq!(ring.label, format!("{lead} usage: {left}% left"));
            assert_eq!(ring.fraction, left as f32 / 100.0);

            let bar = chip(account, "Codex", NOW, AccountUsageDisplay::Left);
            assert_eq!(bar.text, format!("{left}% left · {reset}"));
            assert_eq!(bar.usage_fraction, fraction);

            let row = choice_chip(account, NOW, AccountUsageDisplay::Left);
            assert_eq!(row.text, format!("{lead}: {left}% left · {reset}"));
            assert_eq!(row.usage_fraction, fraction);

            let accounts = app.chat_accounts(Provider::Codex, &recipe).unwrap();
            let choice = accounts
                .choices
                .iter()
                .find(|choice| *choice.id == id)
                .unwrap();
            assert!(
                choice.detail.contains(&format!("{lead}: {left}% left")),
                "{}",
                choice.detail
            );
            assert_eq!(choice.usage_fraction, fraction);
        }
    }

    /// A window whose reset time has passed since its figure was read no
    /// longer leads; with every window refilled, each summary says so
    /// rather than showing the old figure.
    #[test]
    fn every_summary_passes_over_refilled_windows() {
        let now = unix_seconds(NOW);
        // Read two minutes ago; the session reset a minute ago.
        let read = NOW - 120_000;
        let mut weekly = window(0.3, Some(now + 86_400));
        weekly.key = "weekly".into();
        weekly.kind = WindowKind::Weekly;
        weekly.label = "Weekly".into();
        let refilled_session = window(0.99, Some(now - 60));
        let some = state_with(Some(snapshot(vec![refilled_session.clone(), weekly], read)));
        assert_eq!(some.headline(NOW).unwrap().label, "Weekly");
        assert_eq!(
            account_gauge(&some, NOW, AccountUsageDisplay::Left)
                .unwrap()
                .label,
            "Weekly usage: 70% left"
        );
        assert_eq!(
            chip(&some, "Claude", NOW, AccountUsageDisplay::Left).usage_fraction,
            Some(0.7)
        );
        assert!(!some.refilled(NOW));

        let all = state_with(Some(snapshot(vec![refilled_session.clone()], read)));
        assert_eq!(all.headline(NOW), None);
        assert!(all.refilled(NOW));
        let gauge = account_gauge(&all, NOW, AccountUsageDisplay::Left).unwrap();
        assert_eq!(gauge.fraction, 1.0);
        // One model's allowance still running does not stand in for the
        // account's refilled windows.
        let mut fable = window(0.6, Some(now + 86_400));
        fable.key = "weekly_scoped:fable".into();
        fable.kind = WindowKind::Scoped;
        fable.label = "Weekly · Fable".into();
        let mut refilled_weekly = window(0.5, Some(now - 30));
        refilled_weekly.key = "weekly".into();
        refilled_weekly.kind = WindowKind::Weekly;
        let account_wide = state_with(Some(snapshot(
            vec![refilled_session.clone(), refilled_weekly, fable.clone()],
            read,
        )));
        for state in [&all, &account_wide] {
            assert_eq!(state.headline(NOW), None);
            assert!(state.refilled(NOW));
            for summary in [
                chip(state, "Claude", NOW, AccountUsageDisplay::Left),
                choice_chip(state, NOW, AccountUsageDisplay::Left),
            ] {
                assert_eq!(summary.text, "Refilled");
                assert_eq!(summary.usage_fraction, Some(1.0));
                assert_eq!(summary.tone, ChipTone::Stale);
            }
        }

        // Nor does that allowance refilling lift a limit on the account.
        let mut refilled_fable = fable;
        refilled_fable.used = 1.0;
        refilled_fable.resets_at = Some(now - 30);
        let mut limited = snapshot(vec![window(0.2, Some(now + 3_600)), refilled_fable], read);
        limited.ordinary_usage_allowed = Some(false);
        let limited = state_with(Some(limited));
        assert_eq!(
            chip(&limited, "Claude", NOW, AccountUsageDisplay::Left).text,
            "Limited"
        );
        assert_eq!(
            account_gauge(&limited, NOW, AccountUsageDisplay::Left)
                .unwrap()
                .tone,
            ChipTone::Exhausted
        );
    }

    #[test]
    fn an_expired_limiting_window_stops_coloring_current_usage_as_exhausted() {
        let now = unix_seconds(NOW);
        let mut session = window(1.0, Some(now));
        session.binding = true;
        let mut weekly = window(0.2, Some(now + 3_600));
        weekly.key = "weekly".into();
        weekly.kind = WindowKind::Weekly;
        weekly.label = "Weekly".into();
        let mut lifted = snapshot(vec![session, weekly], NOW - 120_000);
        assert_eq!(lifted.status, UsageStatus::Limited);
        lifted.ordinary_usage_allowed = Some(false);

        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.account_ui.now_ms = NOW;
        let id = Account::system(Provider::Codex).id();
        let usage = app.account_ui.account_mut(&id).unwrap().usage_for_test();
        usage.present = true;
        usage.snapshot = Some(lifted);
        let account = app.account_ui.account(&id).unwrap();
        let mode = AccountUsageDisplay::Left;
        let before = NOW - 1;
        assert_eq!(chip(account, "Codex", before, mode).text, "Limited");
        assert_eq!(
            account_gauge(account, before, mode).unwrap().tone,
            ChipTone::Exhausted
        );
        let gauge = account_gauge(account, NOW, mode).unwrap();
        assert_eq!(gauge.label, "Weekly usage: 80% left");
        assert_eq!(gauge.tone, ChipTone::Current);
        for summary in [
            chip(account, "Codex", NOW, mode),
            choice_chip(account, NOW, mode),
        ] {
            assert_eq!(summary.usage_fraction, Some(0.8));
            assert_eq!(summary.tone, ChipTone::Current);
            let tooltip = summary.tooltip.plain();
            assert!(tooltip.contains("Session: Refilled"), "{tooltip}");
            assert!(!tooltip.contains("Limited until it resets"), "{tooltip}");
        }
        let selected = vec!["window:session".to_owned()];
        let preview = preview_chips(account, "Codex", NOW, Some(&selected), mode);
        assert_eq!(preview[0].text, "Session: Refilled");
        assert_eq!(preview[0].tone, ChipTone::Stale);
        let choices = app
            .account_ui
            .choices(mode)
            .0
            .get(&Provider::Codex)
            .unwrap();
        let choice = choices
            .accounts
            .iter()
            .find(|choice| choice.id == id)
            .unwrap();
        assert!(
            choice.detail.contains("Weekly: 80% left"),
            "{}",
            choice.detail
        );
        assert_eq!(choice.tone, ChipTone::Current);
    }

    #[test]
    fn only_an_exhausted_account_window_refilling_can_clear_an_explicit_denial() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.account_ui.now_ms = NOW;
        let id = Account::system(Provider::Codex).id();
        let now = unix_seconds(NOW);
        for (kind, used, still_current) in [
            (WindowKind::Session, 0.1, false),
            (WindowKind::Session, 0.1, true),
            (WindowKind::Scoped, 1.0, false),
        ] {
            let mut expired = window(used, Some(now));
            expired.kind = kind;
            let mut windows = vec![expired];
            if still_current {
                let mut weekly = window(0.2, Some(now + 3_600));
                weekly.key = "weekly".into();
                weekly.kind = WindowKind::Weekly;
                windows.push(weekly);
            }
            let mut denied = snapshot(windows, NOW - 120_000);
            denied.ordinary_usage_allowed = Some(false);
            denied.refresh_status(true, false);
            let usage = app.account_ui.account_mut(&id).unwrap().usage_for_test();
            usage.present = true;
            usage.snapshot = Some(denied);
            let account = app.account_ui.account(&id).unwrap();
            let mode = AccountUsageDisplay::Left;
            assert!(!account.refilled(NOW));
            assert_eq!(chip(account, "Codex", NOW, mode).text, "Limited");
            assert_eq!(choice_chip(account, NOW, mode).text, "Limited");
            let gauge = account_gauge(account, NOW, mode).unwrap();
            assert!(gauge.label.starts_with("Limited"), "{}", gauge.label);
            assert_eq!(gauge.tone, ChipTone::Exhausted);
            let choices = app
                .account_ui
                .choices(mode)
                .0
                .get(&Provider::Codex)
                .unwrap();
            let choice = choices
                .accounts
                .iter()
                .find(|choice| choice.id == id)
                .unwrap();
            assert!(choice.detail.contains("Limited"), "{}", choice.detail);
            assert_eq!(choice.usage_fraction, None);
        }
    }

    /// Claude marks one model's exhausted weekly allowance as the binding
    /// limit while the account keeps working on every other model.
    #[test]
    fn a_chip_leads_with_the_account_not_one_models_allowance() {
        let mut scoped = window(1.0, None);
        scoped.key = "weekly_scoped:fable".into();
        scoped.kind = WindowKind::Scoped;
        scoped.label = "Weekly · Fable".into();
        scoped.binding = true;
        let mut weekly = window(0.95, None);
        weekly.key = "weekly_all".into();
        weekly.kind = WindowKind::Weekly;
        weekly.label = "Weekly".into();
        let state = state_with(Some(snapshot(
            vec![window(0.43, None), weekly, scoped],
            NOW,
        )));
        let chip = chip(&state, "Claude", NOW, AccountUsageDisplay::Left);
        assert_eq!(chip.text, "5% left");
        assert!(
            chip.tooltip.plain().contains("Weekly · Fable: 0% left"),
            "{}",
            chip.tooltip.plain()
        );
    }

    #[test]
    fn a_chip_takes_the_warning_or_error_tone_as_its_account_runs_out() {
        let tone = |used: f32, status: UsageStatus| {
            let mut snapshot = snapshot(vec![window(used, None)], NOW);
            snapshot.status = status;
            chip(
                &state_with(Some(snapshot)),
                "Claude",
                NOW,
                AccountUsageDisplay::Left,
            )
        };
        assert_eq!(tone(0.05, UsageStatus::Ok).tone, ChipTone::Current);
        assert_eq!(tone(0.8, UsageStatus::Ok).tone, ChipTone::Low);
        // The provider's own verdict counts even below the local thresholds.
        assert_eq!(tone(0.5, UsageStatus::Warning).tone, ChipTone::Low);
        let exhausted = tone(1.0, UsageStatus::Limited);
        assert_eq!(exhausted.tone, ChipTone::Exhausted);
        assert!(exhausted.essential, "a narrow bar still says 0% left");
        assert_eq!(tone(0.95, UsageStatus::Ok).tone, ChipTone::Exhausted);
        assert!(ChipTone::Current.color().is_none());
        assert!(ChipTone::Exhausted.color().is_some());

        // Old figures stay muted however low they were.
        let mut old = snapshot(
            vec![window(1.0, None)],
            NOW - schedule::DISPLAY_STALE_AFTER - 1,
        );
        old.status = UsageStatus::Limited;
        assert_eq!(
            chip(
                &state_with(Some(old)),
                "Claude",
                NOW,
                AccountUsageDisplay::Left
            )
            .tone,
            ChipTone::Stale
        );
    }

    #[test]
    fn a_limit_without_a_window_reads_as_limited_not_unlimited() {
        // Muse reports a login with no subscription allowance this way.
        let mut limited = snapshot(Vec::new(), NOW);
        limited.status = UsageStatus::Limited;
        limited.detail = Some("This Muse login has no subscription allowance".into());
        let summary = chip(
            &state_with(Some(limited)),
            "Muse",
            NOW,
            AccountUsageDisplay::Left,
        );
        assert_eq!(summary.text, "Limited");
        assert_eq!(summary.tone, ChipTone::Attention);
        assert_eq!(
            summary.tooltip.plain(),
            "This Muse login has no subscription allowance"
        );

        let unlimited = chip(
            &state_with(Some(snapshot(Vec::new(), NOW))),
            "Muse",
            NOW,
            AccountUsageDisplay::Left,
        );
        assert_eq!(unlimited.text, "No limits");

        // As Muse's own account shows it: a login with no allowance at all,
        // not a limit that will reset, and a check that failed before any
        // answer, which its popover offers Sign in for.
        let mut muse = AccountState::new(Account::system(Provider::Muse));
        muse.usage_for_test().present = true;
        let mut limited = snapshot(Vec::new(), NOW);
        limited.status = UsageStatus::Limited;
        muse.usage_for_test().snapshot = Some(limited);
        assert_eq!(
            chip(&muse, "Muse", NOW, AccountUsageDisplay::Left).text,
            "No allowance"
        );
        muse.usage_for_test().snapshot = None;
        muse.usage_for_test().failure = Some("Muse did not answer within 30 seconds".into());
        assert_eq!(
            chip(&muse, "Muse", NOW, AccountUsageDisplay::Left).text,
            "Check failed"
        );
    }

    #[test]
    fn old_figures_and_figures_from_before_a_reset_are_shown_as_of_when_they_were_read() {
        let observed = NOW - schedule::DISPLAY_STALE_AFTER - 1;
        let old = chip(
            &state_with(Some(snapshot(vec![window(0.5, None)], observed))),
            "Claude",
            NOW,
            AccountUsageDisplay::Left,
        );
        assert_eq!(old.tone, ChipTone::Stale);
        assert!(old.text.starts_with("50% left · updated "), "{}", old.text);

        let reset = unix_seconds(NOW) - 60;
        let before_reset = snapshot(vec![window(0.9, Some(reset))], NOW - 5 * 60_000);
        assert!(reset_since(&before_reset, NOW));
        assert_eq!(
            chip(
                &state_with(Some(before_reset)),
                "Claude",
                NOW,
                AccountUsageDisplay::Left
            )
            .tone,
            ChipTone::Stale
        );
    }

    #[test]
    fn codex_status_and_tooltip_age_the_windows_a_partial_report_omits() {
        use serde_json::json;

        let mut reading = account::codex::parse_rate_limits(
            &json!({"rateLimits": {
                "primary": {"usedPercent": 30, "resetsAt": unix_seconds(NOW) + 3600},
                "secondary": {"usedPercent": 99, "resetsAt": unix_seconds(NOW) - 60},
            }}),
            NOW - 120_000,
        );
        let update = account::codex::parse_update(&json!({"rateLimits": {
            "primary": {"usedPercent": 35, "resetsAt": unix_seconds(NOW) + 3600},
        }}))
        .unwrap();
        assert!(LiveReport::CodexLimits(update).apply(&mut reading, NOW, NOW));

        let mut state = AccountState::new(Account::system(Provider::Codex));
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot = Some(reading);
        let summary = chip(&state, "Codex", NOW, AccountUsageDisplay::Left);
        assert!(summary.text.starts_with("65% left"), "{}", summary.text);
        assert!(summary.tooltip.plain().contains("Refilled"));
    }

    #[test]
    fn a_signed_out_account_asks_for_a_sign_in_and_an_unanswered_one_says_so() {
        let signed_out = UsageSnapshot::state(UsageStatus::NeedsLogin, "signed out", NOW);
        let chip_for_login = chip(
            &state_with(Some(signed_out)),
            "Claude",
            NOW,
            AccountUsageDisplay::Left,
        );
        assert_eq!(chip_for_login.text, "Sign in");
        assert_eq!(chip_for_login.tone, ChipTone::Attention);
        assert!(chip_for_login.essential);

        assert_eq!(
            chip(&state_with(None), "Claude", NOW, AccountUsageDisplay::Left).text,
            "Checking…"
        );
        let mut failed = state_with(None);
        failed.usage_for_test().failure = Some("Claude Code did not answer".into());
        assert_eq!(
            chip(&failed, "Claude", NOW, AccountUsageDisplay::Left).text,
            "Unavailable"
        );
    }

    #[test]
    fn a_failed_check_keeps_figures_but_marks_the_status_bar_stale() {
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
        snapshot.windows = vec![window(0.42, None)];
        let mut state = state_with(Some(snapshot));
        let current = chip(&state, "Codex", NOW, AccountUsageDisplay::Left);
        assert_ne!(current.tone, ChipTone::Stale);
        assert!(!current.tooltip.plain().contains("Last check failed"));
        state.usage_for_test().failure = Some("Codex could not read usage just now".into());
        let failed = chip(&state, "Codex", NOW, AccountUsageDisplay::Left);
        assert_eq!(failed.text, current.text);
        assert_eq!(failed.tone, ChipTone::Stale);
        assert!(
            failed
                .tooltip
                .plain()
                .ends_with("\nLast check failed: Codex could not read usage just now")
        );
    }

    #[test]
    fn a_login_terminal_runs_the_probed_cli_at_home_and_is_not_an_agent() {
        let launch = login_launch(
            &Account::system(Provider::Claude),
            Path::new("/opt/bin/claude"),
            PathBuf::from("/home/reader"),
            false,
        )
        .expect("Claude has a login command");
        assert_eq!(launch.program, "/opt/bin/claude");
        assert_eq!(launch.arguments, ["auth", "login", "--claudeai"]);
        assert_eq!(launch.working_directory, Path::new("/home/reader"));
        assert_eq!(
            launch
                .environment
                .get("CLAUDE_CONFIG_DIR")
                .map(String::as_str),
            // The home every system launch exports: none unless cagents was
            // started with one, since an explicit default would move the
            // login's record out of `~/.claude.json`.
            Account::system(Provider::Claude)
                .launch_home()
                .as_deref()
                .and_then(Path::to_str)
        );
        // Unset when not exported, so the daemon's own value is not inherited.
        assert_eq!(
            launch.unset_environment.contains("CLAUDE_CONFIG_DIR"),
            Account::system(Provider::Claude).launch_home().is_none()
        );
        assert!(signs_in(&Account::system(Provider::Claude), &launch));
        assert_eq!(Provider::recognize_launch(&launch), None);
        assert!(is_sign_in(&launch));

        let managed = Account::managed(
            Provider::Codex,
            uuid::Uuid::from_u128(1),
            PathBuf::from("/accounts/work"),
        );
        for (device, arguments) in [
            (false, &["login"][..]),
            (true, &["login", "--device-auth"][..]),
        ] {
            let launch = login_launch(
                &managed,
                Path::new("/usr/bin/codex"),
                PathBuf::from("/h"),
                device,
            )
            .expect("Codex logs in");
            assert_eq!(launch.arguments, arguments);
            assert_eq!(Provider::recognize_launch(&launch), None);
            assert_eq!(
                launch.environment.get("CODEX_HOME").map(String::as_str),
                Some("/accounts/work")
            );
            assert!(is_sign_in(&launch));
        }
    }

    /// Antigravity's account is an option of its login command, so the
    /// sign-in is matched by the home the command names.
    #[test]
    fn an_antigravity_sign_in_signs_in_the_account_whose_home_it_names() {
        let work = Account::managed(
            Provider::Antigravity,
            uuid::Uuid::from_u128(7),
            PathBuf::from("/accounts/antigravity/work"),
        );
        let other = Account::managed(
            Provider::Antigravity,
            uuid::Uuid::from_u128(8),
            PathBuf::from("/accounts/antigravity/other"),
        );
        let system = Account::system(Provider::Antigravity);
        let launch = login_launch(&work, Path::new("/usr/bin/agy"), PathBuf::from("/h"), false)
            .expect("Antigravity logs in");
        assert_eq!(
            launch.arguments,
            [
                "acp",
                "--gemini_dir",
                "/accounts/antigravity/work",
                "--login",
                "--disable-telemetry"
            ]
        );
        assert_eq!(Provider::recognize_launch(&launch), None);
        assert!(is_sign_in(&launch));
        assert!(signs_in(&work, &launch));
        assert!(!signs_in(&other, &launch));
        assert!(!signs_in(&system, &launch));
        assert!(!signs_in(&Account::system(Provider::Claude), &launch));
        assert!(!names_home(Provider::Claude, &launch));
        assert!(names_home(Provider::Antigravity, &launch));

        // The system account's sign-in names no home.
        let launch = login_launch(
            &system,
            Path::new("/usr/bin/agy"),
            PathBuf::from("/h"),
            false,
        )
        .expect("Antigravity logs in");
        assert_eq!(launch.arguments, ["acp", "--login", "--disable-telemetry"]);
        assert!(is_sign_in(&launch));
        assert!(signs_in(&system, &launch));
        assert!(!signs_in(&work, &launch));

        // Only the login command is a sign-in, whatever home it names.
        let mut chat =
            login_launch(&work, Path::new("/usr/bin/agy"), PathBuf::from("/h"), false).unwrap();
        chat.arguments = ["acp", "--gemini_dir", "/accounts/antigravity/work"]
            .map(str::to_owned)
            .into();
        assert!(!is_sign_in(&chat));
        chat.arguments = [
            "acp",
            "--gemini_dir",
            "relative",
            "--login",
            "--disable-telemetry",
        ]
        .map(str::to_owned)
        .into();
        assert!(!is_sign_in(&chat), "an unreadable home is no sign-in");
    }

    /// Antigravity reports no address, so several of its accounts are told
    /// apart by the order they were added until the reader names them.
    #[test]
    fn several_antigravity_accounts_are_numbered_until_named() {
        let mut app = context_inspector_test_app(false);
        // An account with an address, which needs no number.
        let addressed = app
            .account_ui
            .add_managed_fixture(Provider::Antigravity, 9100);
        let homes = app.account_ui.homes.clone().unwrap();
        let add = |app: &mut Cagents, key: u128| {
            let key = uuid::Uuid::from_u128(key);
            let mut registry = app.account_ui.registry.clone();
            registry
                .register(
                    registry::Registered {
                        key,
                        provider: Provider::Antigravity,
                        linked_home: None,
                        label: None,
                        email: None,
                        organization: None,
                        added_at: 0,
                    },
                    &[],
                )
                .unwrap();
            app.account_ui.set_registry(registry);
            Account::managed(
                Provider::Antigravity,
                key,
                homes.path(Provider::Antigravity, key),
            )
            .id()
        };
        let name = |app: &Cagents, id: &AccountId| {
            app.account_ui
                .display_name(app.account_ui.account(id).unwrap())
        };
        let first = add(&mut app, 9101);
        assert_eq!(name(&app, &first), "Antigravity account");
        let second = add(&mut app, 9102);
        assert_eq!(name(&app, &first), "Antigravity account 1");
        assert_eq!(name(&app, &second), "Antigravity account 2");
        assert!(!name(&app, &addressed).contains("account"));
        app.account_ui.set_fixture_label(&second, Some("Work"));
        assert_eq!(name(&app, &first), "Antigravity account");
        assert_eq!(name(&app, &second), "Work");
    }

    #[test]
    fn linked_antigravity_homes_with_the_same_basename_are_distinguished_in_both_pickers() {
        let provider = Provider::Antigravity;
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let mut registry = app.account_ui.registry.clone();
        let homes = [
            ("work/config/.gemini", "Antigravity · work/config/.gemini"),
            (
                "personal/config/.gemini",
                "Antigravity · personal/config/.gemini",
            ),
            ("spare/separate", "Antigravity · separate"),
        ];
        let expected = homes.map(|(relative, label)| {
            let home = directory.path().join(relative);
            std::fs::create_dir_all(&home).unwrap();
            let key = registry
                .link(provider, uuid::Uuid::new_v4(), home.clone(), None, None, 0)
                .unwrap();
            (Account::linked(provider, key, home).id(), label)
        });
        app.account_ui.set_registry(registry);
        for (id, _) in &expected {
            app.account_ui
                .account_mut(id)
                .unwrap()
                .usage_for_test()
                .present = true;
        }
        let session = crate::chat::fresh_session(
            provider,
            crate::model::TerminalId::new(),
            "/fixture".into(),
            &Account::system(provider),
        )
        .unwrap();
        let choices = app.chat_accounts(provider, &session.launch.recipe).unwrap();
        let settings = app
            .default_account_choices()
            .into_iter()
            .find_map(|(agent, choices)| (agent == provider).then_some(choices))
            .unwrap();
        for (id, label) in expected {
            assert!(
                choices
                    .choices
                    .iter()
                    .any(|choice| choice.id == &id && choice.label == label)
            );
            assert!(
                settings
                    .iter()
                    .any(|choice| choice.id == id && choice.label == label)
            );
        }
    }

    /// A chat's rejection is reported against the account it runs on, not
    /// against the provider's system account.
    #[test]
    fn an_antigravity_rejection_is_reported_against_the_chats_own_account() {
        let mut app = context_inspector_test_app(false);
        let managed = app
            .account_ui
            .add_managed_fixture(Provider::Antigravity, 9001);
        let account = app.account_ui.account(&managed).unwrap().account.clone();
        let mut recipe = LaunchRecipe {
            program: "agy".into(),
            arguments: vec!["acp".into()],
            working_directory: PathBuf::from("/work"),
            environment: BTreeMap::new(),
            unset_environment: BTreeSet::new(),
        };
        account.bind_home(&mut recipe).unwrap();
        assert_eq!(
            app.reporting_account(Provider::Antigravity, &recipe),
            Some(managed.clone())
        );
        let system = Account::system(Provider::Antigravity).id();
        recipe.arguments = vec!["acp".into()];
        assert_eq!(
            app.reporting_account(Provider::Antigravity, &recipe),
            app.account_ui.account(&system).map(|_| system)
        );
        assert!(
            app.chat_accounts(Provider::Antigravity, &recipe).is_some(),
            "its conversations offer an account picker"
        );
    }

    #[test]
    fn a_muse_sign_in_signs_in_its_system_account() {
        let system = Account::system(Provider::Muse);
        let launch = login_launch(
            &system,
            Path::new("/opt/bin/muse-upstream"),
            PathBuf::from("/h"),
            false,
        )
        .expect("Muse logs in");
        assert_eq!(launch.arguments, ["login"]);
        assert_eq!(Provider::recognize_launch(&launch), None);
        assert!(is_sign_in(&launch));
        assert!(signs_in(&system, &launch));
        assert!(!signs_in(&Account::system(Provider::Codex), &launch));
        let claude = login_launch(
            &Account::system(Provider::Claude),
            Path::new("/opt/bin/claude"),
            PathBuf::from("/h"),
            false,
        )
        .expect("Claude logs in");
        assert!(!signs_in(&Account::system(Provider::Codex), &claude));
    }

    #[test]
    fn only_a_providers_sign_in_is_kept_off_the_disk() {
        let recipe = |program: &str, arguments: &[&str]| LaunchRecipe {
            unset_environment: Default::default(),
            program: program.to_owned(),
            arguments: arguments
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
            working_directory: PathBuf::from("/h"),
            environment: BTreeMap::new(),
        };
        assert!(is_sign_in(&recipe("/opt/bin/claude", &["auth", "login"])));
        assert!(is_sign_in(&recipe(
            "claude",
            &["auth", "login", "--claudeai"]
        )));
        assert!(is_sign_in(&recipe("codex", &["login"])));
        assert!(is_sign_in(&recipe("codex", &["login", "--device-auth"])));
        // Muse's login runs through its upstream executable, as cagents
        // starts it, or through the `muse` a reader types.
        assert!(is_sign_in(&recipe("/opt/bin/muse-upstream", &["login"])));
        assert!(is_sign_in(&recipe("muse", &["login"])));
        assert!(!is_sign_in(&recipe("muse-upstream", &["acp"])));
        assert!(!is_sign_in(&recipe("agy", &["login"])));
        assert!(is_sign_in(&recipe(
            "/usr/bin/agy",
            &["acp", "--login", "--disable-telemetry"]
        )));
        assert!(!is_sign_in(&recipe("agy", &["acp"])));
        assert!(!is_sign_in(&recipe("claude", &[])));
        assert!(!is_sign_in(&recipe("claude", &["login"])));
        assert!(!is_sign_in(&recipe(
            "claude",
            &["auth", "login", "--console"]
        )));
        assert!(!is_sign_in(&recipe("codex", &["login", "--api-key"])));
        assert!(!is_sign_in(&recipe("/bin/fish", &["login"])));
    }

    #[test]
    fn a_conversation_runs_on_the_account_its_recipe_points_at() {
        let mut state = State::default();
        let managed = state.add_managed_fixture(Provider::Claude, 5);
        let home = state
            .account(&managed)
            .unwrap()
            .account
            .resolved_home()
            .unwrap();
        let mut recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/w"),
            environment: BTreeMap::new(),
        };
        let choices = ProviderChoices::of(&state, Provider::Claude, AccountUsageDisplay::Left);
        let found = |recipe: &LaunchRecipe| {
            choices
                .running(recipe)
                .map(|index| choices.accounts[index].id.clone())
        };
        assert_eq!(found(&recipe), Some(Account::system(Provider::Claude).id()));
        recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), home.display().to_string());
        assert_eq!(found(&recipe), Some(managed));
        recipe
            .environment
            .insert("CLAUDE_CONFIG_DIR".into(), "/somewhere/else".into());
        assert_eq!(found(&recipe), None);
        // An unset home is the CLI's default: the system login's, unless
        // this window's system account names a home of its own.
        recipe.environment.remove("CLAUDE_CONFIG_DIR");
        recipe.unset_environment.insert("CLAUDE_CONFIG_DIR".into());
        assert_eq!(
            found(&recipe),
            Account::system(Provider::Claude)
                .launch_home()
                .is_none()
                .then(|| Account::system(Provider::Claude).id())
        );
    }

    /// Escape returns the keyboard to the control that opened the account
    /// menu; with none open, it leaves the keyboard alone.
    #[test]
    fn dismissing_an_account_menu_returns_to_its_control() {
        use crate::app::tests::task_focuses;
        let mut app = context_inspector_test_app(false);
        app.account_ui.table.add_menu = true;
        assert_eq!(app.account_escape_opener(), Some(table::add_id()));
        let task = app.update_account_ui(Action::Dismiss(table::add_id()));
        assert!(!app.account_ui.table.add_menu);
        assert_eq!(task_focuses(task, &table::add_id()), (true, false));
        assert_eq!(app.account_escape_opener(), None);
        let task = app.update_account_ui(Action::Dismiss(table::add_id()));
        assert_eq!(task_focuses(task, &table::add_id()), (false, true));
    }
}

#[cfg(test)]
mod app_tests {
    /// Antigravity's probe answers a working sign-in with its plan and each
    /// model pool's quota. That system login is listed, with its plan; its
    /// chip names the pool with least left, and says why when the quota
    /// could not be read. Signed out, it asks for sign-in again.
    #[test]
    fn a_signed_in_antigravity_login_shows_its_model_pools_or_why_it_cannot() {
        const TIMED_OUT: &str = "Antigravity took too long to report its usage limits.";
        let mut app = context_inspector_test_app(false);
        let provider = Provider::Antigravity;
        let id = Account::system(provider).id();
        app.account_ui.installed.insert(provider, true);
        assert!(!table::row_ids_for_test(&app.account_ui, provider).contains(&id));
        let answer = |app: &mut Cagents, status, plan: Option<&str>, windows: Vec<UsageWindow>| {
            let now = app.account_ui.now_ms;
            let (_, ticket) = admit_actual_ticket(app, &id, now);
            let mut snapshot = UsageSnapshot::state(status, TIMED_OUT, now);
            snapshot.plan_display_name = plan.map(str::to_owned);
            if !windows.is_empty() {
                snapshot.detail = None;
            }
            snapshot.windows = windows;
            drop(
                app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                    Outcome::Answered {
                        catalog: None,
                        identity: plan.map(|plan| Identity {
                            plan: Some(plan.into()),
                            ..Identity::default()
                        }),
                        snapshot: Box::new(snapshot),
                    },
                    false,
                )))),
            );
            app.account_ui.now_ms = now + schedule::MANUAL_DEBOUNCE + 1;
        };
        let shown = |app: &Cagents| {
            chip(
                app.account_ui.account(&id).unwrap(),
                "Antigravity",
                app.account_ui.now_ms,
                AccountUsageDisplay::Left,
            )
        };

        answer(&mut app, UsageStatus::Ok, Some("Google AI Pro"), Vec::new());
        assert!(table::row_ids_for_test(&app.account_ui, provider).contains(&id));
        let state = app.account_ui.account(&id).unwrap();
        let snapshot = state.usage().snapshot.as_ref().unwrap();
        assert_eq!(snapshot.plan_display_name.as_deref(), Some("Google AI Pro"));
        let unread = shown(&app);
        assert_eq!(unread.text, "Limits unavailable");
        assert_eq!(unread.usage_fraction, None);
        assert_eq!(unread.tone, ChipTone::Stale);
        assert!(
            unread.tooltip.plain().contains(TIMED_OUT),
            "{}",
            unread.tooltip.plain()
        );
        assert_eq!(
            unread_limits(provider, snapshot).as_deref(),
            Some(TIMED_OUT)
        );
        // Claude and Codex logins can have no limits at all, and say so.
        assert_eq!(unread_limits(Provider::Claude, snapshot), None);
        // A status-bar pick of pools saved earlier says why there are none,
        // not that each pick went unreported.
        let picked = vec![
            "window:agy:Gemini Models:gemini-5h".to_owned(),
            "window:agy:Claude and GPT models:3p-weekly".to_owned(),
        ];
        let previews = preview_chips(
            app.account_ui.account(&id).unwrap(),
            "Antigravity",
            app.account_ui.now_ms,
            Some(&picked),
            AccountUsageDisplay::Left,
        );
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].text, "Limits unavailable");
        assert!(!previews[0].tooltip.plain().contains("not reported"));
        assert_eq!(
            picked
                .iter()
                .map(|row| preview_row_name(row))
                .collect::<Vec<_>>(),
            ["Gemini Models · 5-hour", "Claude and GPT models · Weekly"]
        );

        let now_seconds = unix_seconds(app.account_ui.now_ms);
        let pooled = |pool: &str, period: &str, used: f32, reset_in: i64| UsageWindow {
            key: format!("agy:{pool}:{period}"),
            kind: account::WindowKind::Scoped,
            label: format!("{pool} · {period}"),
            used,
            resets_at: Some(now_seconds + reset_in),
            span_secs: None,
            binding: false,
        };
        answer(
            &mut app,
            UsageStatus::Warning,
            Some("Google AI Pro"),
            vec![
                pooled("Gemini Models", "5-hour", 0.35, 2 * 3600),
                pooled("Gemini Models", "Weekly", 0.19, 4 * 86_400),
                pooled("Claude and GPT models", "5-hour", 0.86, 3 * 3600),
                pooled("Claude and GPT models", "Weekly", 0.58, 5 * 86_400),
            ],
        );
        let quota = shown(&app);
        assert!(
            quota
                .text
                .starts_with("Claude and GPT models · 5-hour: 14% left · "),
            "{}",
            quota.text
        );
        assert_eq!(quota.tone, ChipTone::Low);
        // Every pool's windows are behind it, with what is left of each.
        let tip = quota.tooltip.plain();
        for row in [
            "Gemini Models · 5-hour",
            "Gemini Models · Weekly",
            "Claude and GPT models · Weekly",
        ] {
            assert!(tip.contains(row), "{tip}");
        }
        assert!(!tip.contains("Limits"), "{tip}");

        answer(&mut app, UsageStatus::NeedsLogin, None, Vec::new());
        assert_eq!(app.account_ui.provider_status(provider), "Sign in again");
    }

    /// A check saved before cagents read Antigravity's quota does not
    /// claim Antigravity cannot report one.
    #[test]
    fn a_saved_check_from_before_quota_says_it_is_not_checked_yet() {
        let mut snapshot = UsageSnapshot::state(
            UsageStatus::Ok,
            "Antigravity does not report usage limits",
            1,
        );
        assert_eq!(
            unread_limits(Provider::Antigravity, &snapshot).as_deref(),
            Some("Antigravity's usage limits haven't been checked yet.")
        );
        snapshot.detail = None;
        assert_eq!(
            unread_limits(Provider::Antigravity, &snapshot).as_deref(),
            Some("Antigravity didn't return any usage limits for this account.")
        );
        snapshot.status = UsageStatus::NeedsLogin;
        assert_eq!(unread_limits(Provider::Antigravity, &snapshot), None);
    }

    #[test]
    fn codex_device_relogin_keeps_the_home_and_other_browser_preparation() {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Codex, 513);
        let home = app
            .account_ui
            .account(&id)
            .unwrap()
            .account
            .resolved_home()
            .unwrap();
        app.account_ui.browser_preparing = true;
        let _ = app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into()));
        assert!(app.account_ui.browser_preparing);
        assert!(
            app.account_ui.logins.is_empty(),
            "re-login must not add another home"
        );
        let card = app.sign_in_card(Provider::Codex, &home).unwrap();
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            panic!("sign-in terminal expected");
        };
        assert_eq!(session.launch.arguments, ["login", "--device-auth"]);
        assert_eq!(
            session.launch.environment["CODEX_HOME"],
            home.display().to_string()
        );
        let count = app.durable.cards.len();
        let _ = app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into()));
        assert_eq!(
            app.durable.cards.len(),
            count,
            "same-home login cannot race"
        );
        let _ = app.open_login(&id, Provider::Codex, true, Err("fixture".into()));
        assert!(app.account_ui.browser_preparing);
    }

    #[test]
    fn a_slow_relogin_remains_intentional_until_verified_and_then_releases_intent() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let reply = signed_in_as(&mut app, &id, "work@example.com");
        let _ = app.update(reply);
        let _ = app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into()));
        let state = app.account_ui.account_mut(&id).unwrap();
        state
            .schedule_for_test()
            .await_login(now_ms() - 2 * account::schedule::LOGIN_WATCH);
        assert!(!state.schedule().awaiting_login(now_ms()));
        assert!(state.sign_in_terminal.is_some());
        let reply = signed_in_as(&mut app, &id, "new@example.com");
        let _ = app.update(reply);
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("work@example.com")
        );
        accept_reported_login(&mut app, &id);
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("new@example.com")
        );
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.sign_in_terminal.is_none());
        assert!(!state.schedule().awaiting_login(now_ms()));
        // Even if the auth terminal remains open, its completed intent cannot
        // authorize a later replacement of this home's credentials.
        let reply = signed_in_as(&mut app, &id, "unexpected@example.com");
        let _ = app.update(reply);
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("new@example.com")
        );
        assert!(matches!(
            app.account_ui
                .login_conflict(app.account_ui.account(&id).unwrap()),
            Some(LoginConflict::Changed { .. })
        ));
    }

    /// Only a sign-in whose CLI exited cleanly is taken to have written the
    /// record its login is read from; a closed or failed one settles nothing.
    #[test]
    fn a_finished_sign_in_settles_the_next_disagreement_and_a_closed_one_does_not() {
        for (code, signal, settles) in [
            (Some(0), None, true),
            (Some(1), None, false),
            (None, Some("SIGHUP"), false),
        ] {
            let mut app = context_inspector_test_app(false);
            let id = app.account_ui.add_managed_fixture(Provider::Claude, 515);
            let home = app
                .account_ui
                .account(&id)
                .unwrap()
                .account
                .resolved_home()
                .unwrap();
            let _ = app.open_login(&id, Provider::Claude, false, Ok("/tools/claude".into()));
            let card = app.sign_in_card(Provider::Claude, &home).unwrap();
            let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
                unreachable!()
            };
            session.continuity = TerminalContinuity::Exited {
                last_exit: crate::model::TerminalExit {
                    code,
                    signal: signal.map(str::to_owned),
                    occurred_at_unix_ms: 42,
                },
            };
            app.refresh_login_watch(&id, NOW);
            let state = app.account_ui.account(&id).unwrap();
            assert!(state.sign_in_terminal.is_none());
            assert_eq!(
                state.probe.record_finished_login_for_test(),
                settles,
                "{code:?} {signal:?}"
            );
            assert!(
                state.probe.profile_pending(),
                "every completed sign-in verifies fresh profile metadata, independently of settlement eligibility"
            );
        }
    }

    #[test]
    fn failed_relogin_has_one_final_verification_grace() {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 514);
        let home = app
            .account_ui
            .account(&id)
            .unwrap()
            .account
            .resolved_home()
            .unwrap();
        let _ = app.open_login(&id, Provider::Claude, false, Ok("/tools/claude".into()));
        let card = app.sign_in_card(Provider::Claude, &home).unwrap();
        app.cards
            .insert(card, CardRuntime::Failed("fixture failure".into()));
        app.refresh_login_watch(&id, NOW);
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.sign_in_terminal.is_none());
        assert!(state.schedule().awaiting_login(NOW));
        app.refresh_login_watch(&id, NOW + 2 * account::schedule::LOGIN_WATCH);
        assert!(
            !app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .awaiting_login(NOW + 2 * account::schedule::LOGIN_WATCH)
        );
    }

    #[test]
    fn browser_add_is_fenced_before_async_home_creation_and_errors_release_it() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.homes = Some(Homes::at("/cagents-fixture/accounts"));
        let _first = app.add_account(Provider::Codex, false);
        assert!(app.account_ui.browser_preparing);
        let _second = app.add_account(Provider::Codex, false);
        assert!(app.account_ui.logins.is_empty());
        assert!(
            app.status
                .as_ref()
                .is_some_and(|notice| notice.message == account::login::BUSY)
        );
        // A device-code request is independent and cannot clear the browser fence.
        let _ = app.open_account_login(Provider::Codex, true, None, Err("fixture".into()));
        assert!(app.account_ui.browser_preparing);
        let _ = app.open_account_login(Provider::Codex, false, None, Err("fixture".into()));
        assert!(!app.account_ui.browser_preparing);
    }

    #[test]
    fn callback_spawn_failure_retains_pending_row_and_device_choice() {
        let mut app = context_inspector_test_app(false);
        let key = uuid::Uuid::from_u128(511);
        let home = PathBuf::from("/cagents-fixture/accounts/codex").join(key.to_string());
        let _ = app.open_account_login(
            Provider::Codex,
            false,
            None,
            Ok((key, home, "/tools/codex".into(), None)),
        );
        let card = app
            .sign_in_card(Provider::Codex, &app.account_ui.logins[0].home)
            .unwrap();
        assert!(app.codex_browser_busy());
        app.cards
            .insert(card, CardRuntime::Failed(account::login::PORT_BUSY.into()));
        let _ = app.check_logins();
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
        assert!(!app.codex_browser_busy());
        let _ = app.check_logins();
        assert_eq!(
            app.account_ui.logins.len(),
            1,
            "failure is not silently discarded as signed out"
        );
        let launch = login_launch(
            &app.account_ui.logins[0].account(),
            Path::new("/tools/codex"),
            "/fixture".into(),
            true,
        )
        .unwrap();
        assert_eq!(launch.arguments, ["login", "--device-auth"]);
    }

    #[test]
    fn callback_bind_race_answer_retains_row_until_dismissed() {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 512);
        app.account_ui.logins[0].phase = LoginPhase::Verifying;
        let _ = app.update(Message::AccountUi(Action::LoginCallbackBlocked(key)));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
        let _ = app.update(Message::AccountUi(Action::LoginTick));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
    }

    use super::*;
    use crate::account::WindowKind;
    use crate::app::tests::context_inspector_test_app;

    #[test]
    fn usage_preview_toggle_preserves_the_default_row_and_rejects_unknown_rows() {
        let mut app = context_inspector_test_app(false);
        let account = app
            .account_ui
            .accounts
            .iter_mut()
            .find(|state| state.account.provider == Provider::Claude)
            .unwrap();
        account.usage_for_test().present = true;
        let mut usage = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
        usage.windows = vec![
            UsageWindow {
                key: "five_hour".into(),
                kind: account::WindowKind::Session,
                label: "5 hour".into(),
                used: 0.8,
                resets_at: None,
                span_secs: None,
                binding: false,
            },
            UsageWindow {
                key: "weekly".into(),
                kind: account::WindowKind::Weekly,
                label: "Weekly".into(),
                used: 0.2,
                resets_at: None,
                span_secs: None,
                binding: false,
            },
        ];
        account.usage_for_test().snapshot = Some(usage);
        let id = account.id.clone();
        for _ in 0..2 {
            let _ = app.update_account_ui(Action::PreviewRow {
                id: id.clone(),
                key: "window:weekly".into(),
                included: true,
            });
        }
        assert_eq!(
            app.settings.usage_preview_rows["claude"],
            ["window:five_hour", "window:weekly"]
        );
        let _ = app.update_account_ui(Action::PreviewRow {
            id: id.clone(),
            key: "window:missing".into(),
            included: true,
        });
        assert_eq!(app.settings.usage_preview_rows["claude"].len(), 2);
        for key in ["window:five_hour", "window:weekly"] {
            let _ = app.update_account_ui(Action::PreviewRow {
                id: id.clone(),
                key: key.into(),
                included: false,
            });
        }
        assert!(app.settings.usage_preview_rows["claude"].is_empty());
        assert!(!app.settings.usage_preview_rows.contains_key("codex"));
    }

    fn signed_out(app: &mut Cagents) -> AccountId {
        let state = &mut app.account_ui.accounts[0];
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot = Some(UsageSnapshot::state(
            UsageStatus::NeedsLogin,
            "signed out",
            NOW,
        ));
        state.id.clone()
    }

    const NOW: Millis = 1_790_000_000_000;

    fn escape() -> keyboard::Event {
        crate::app::tests::KeyPress::named(keyboard::key::Named::Escape)
            .code(keyboard::key::Code::Escape)
            .event()
    }

    /// An app with one worktree, `/repo`, on screen.
    fn app_in_repo() -> Cagents {
        let mut app = context_inspector_test_app(false);
        *app.sidebar_model.projects = vec![SidebarProject::new(
            crate::model::ProjectId::new(),
            crate::repository::RepositoryId::new(),
            "repo".into(),
            "/repo".into(),
            vec![SidebarWorktree::new(
                crate::model::WorktreeId::new(),
                "/repo".into(),
                None,
                false,
                false,
                None,
                None,
                None,
            )],
            Vec::new(),
        )];
        app.known_worktree_roots = [PathBuf::from("/repo")].into_iter().collect();
        let _ = app.select_worktree("/repo".into(), false);
        app
    }

    /// Opens a Claude sign-in terminal and returns its card and terminal.
    fn open_sign_in(app: &mut Cagents) -> (CardId, TerminalId) {
        let launch = login_launch(
            &Account::system(Provider::Claude),
            Path::new("/opt/bin/claude"),
            PathBuf::from("/home/reader"),
            false,
        )
        .expect("Claude has a login command");
        let (_, terminal) = app.open_login_terminal(launch, "Sign in".into());
        let card = app
            .durable
            .cards
            .iter()
            .find(
                |card| matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal),
            )
            .map(|card| card.id)
            .expect("the login opens a card");
        (card, terminal)
    }

    #[test]
    fn a_sign_in_stays_in_the_strip_it_was_opened_from() {
        let mut app = app_in_repo();
        let (card, _) = open_sign_in(&mut app);
        assert!(app.workspace.order().any(|id| id == card));

        // Rebuilding the scope re-derives every card's worktree; the login's
        // home directory belongs to none, so only its filing keeps it here.
        let _ = app.select_worktree("/repo".into(), false);
        assert!(
            app.workspace.order().any(|id| id == card),
            "the sign-in left the strip it was started from"
        );
    }

    #[test]
    fn a_sign_in_off_the_strip_is_settled_on_the_daemons_word() {
        let mut app = app_in_repo();
        let key = uuid::Uuid::from_u128(21);
        let home = PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string());
        let launch = login_launch(
            &Account::managed(Provider::Claude, key, home.clone()),
            Path::new("/opt/bin/claude"),
            PathBuf::from("/home/reader"),
            false,
        )
        .expect("Claude has a login command");
        let (_, terminal) = app.open_login_terminal(launch, "Sign in".into());
        let card = app
            .durable
            .cards
            .iter()
            .find(
                |card| matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal),
            )
            .map(|card| card.id)
            .expect("the login opens a card");
        app.account_ui.logins.push(Login {
            provider: Provider::Claude,
            key,
            home,
            phase: LoginPhase::Waiting,
            attempts: 0,
            next_check: 0,
            started_at: now_ms(),
            recovered: false,
            after_busy: false,
            duplicate_of: None,
            refusal_noticed: false,
            discard_failures: 0,
            discard_cancelled_code: false,
        });
        let phase = |app: &Cagents| app.account_ui.logins.first().map(|login| login.phase);

        // Until the daemon has taken the terminal on it has nothing to say,
        // and a card that has not started has not ended either.
        let _ = app.update(Message::AccountUi(Action::LoginTick));
        assert_eq!(phase(&app), Some(LoginPhase::Waiting));
        assert!(!app.account_ui.asking_host);

        if let Some(CardState {
            kind: CardKind::Terminal(session),
            ..
        }) = app.card_state_mut(card)
        {
            session.continuity = TerminalContinuity::DetachedSameBoot {
                host_session_id: crate::model::HostSessionId::new("host"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("incarnation"),
            };
        }
        let _ = app.select_worktree("/elsewhere".into(), false);
        assert!(!app.workspace.order().any(|id| id == card));

        // The hidden card goes on showing a running terminal whatever
        // happens to it, so the daemon is asked instead.
        let _ = app.update(Message::AccountUi(Action::LoginTick));
        assert!(app.account_ui.asking_host);
        assert_eq!(phase(&app), Some(LoginPhase::Waiting));
        // An answer about a terminal the sign-in no longer runs is not one
        // about this sign-in.
        let _ = app.update(Message::AccountUi(Action::LoginsEnded(Ok(vec![(
            key,
            TerminalId::new(),
        )]))));
        assert!(!app.account_ui.asking_host);
        assert_eq!(phase(&app), Some(LoginPhase::Waiting));
        let _ = app.update(Message::AccountUi(Action::LoginsEnded(Ok(vec![(
            key, terminal,
        )]))));
        assert_eq!(phase(&app), Some(LoginPhase::Verifying));

        // Settling closes the terminal through the daemon, which no strip
        // on screen can do, and only a close the daemon confirmed retires
        // the card.
        // Nothing signed in, so its pending entry is being abandoned.
        app.account_ui.logins[0].phase = LoginPhase::Discarding;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Ok(Box::new(Settled::Abandoned(None))),
        }));
        assert!(app.account_ui.logins.is_empty());
        assert!(
            app.card_state(card)
                .is_some_and(|state| state.existence.is_open())
        );
        let CardKind::Terminal(source) = app.card_state(card).unwrap().kind.clone() else {
            panic!("the original sign-in terminal remains")
        };
        let _ = app.update(Message::AccountUi(Action::OffstripClosed {
            card,
            requested: false,
            source: Box::new(source.clone()),
            result: Err("unreachable".into()),
        }));
        assert!(
            app.card_state(card)
                .is_some_and(|state| state.existence.is_open())
        );
        let _ = app.update(Message::AccountUi(Action::OffstripClosed {
            card,
            requested: false,
            source: Box::new(source),
            result: Ok(()),
        }));
        assert!(
            app.card_state(card)
                .is_none_or(|state| !state.existence.is_open()),
            "the settled sign-in's card was left open"
        );
        assert!(!app.durable.card_scopes.contains_key(&card));
    }

    // No terminal or close task is polled: these are accepted-message identity
    // controls using the real navigation, exit reducer and public Retry path.
    fn offstrip_close_fixture() -> (Cagents, CardId, TerminalSession) {
        let mut app = app_in_repo();
        let key = uuid::Uuid::from_u128(923);
        let home = PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string());
        let launch = login_launch(
            &Account::managed(Provider::Claude, key, home.clone()),
            Path::new("/opt/bin/claude"),
            PathBuf::from("/home/reader"),
            false,
        )
        .unwrap();
        let (_, terminal) = app.open_login_terminal(launch, "Sign in".into());
        let card = app
            .durable
            .cards
            .iter()
            .find_map(|state| {
                matches!(&state.kind, CardKind::Terminal(session) if session.id == terminal)
                    .then_some(state.id)
            })
            .unwrap();
        let CardKind::Terminal(source) = &mut app.card_state_mut(card).unwrap().kind else {
            panic!("sign-in terminal")
        };
        source.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: crate::model::HostSessionId::new("original-host"),
            boot_id: crate::model::BootId::new("original-boot"),
            host_incarnation: crate::model::HostIncarnation::new("original-incarnation"),
        };
        let source = source.clone();
        app.account_ui.logins.push(Login {
            provider: Provider::Claude,
            key,
            home,
            phase: LoginPhase::Waiting,
            attempts: 0,
            next_check: 0,
            started_at: now_ms(),
            recovered: false,
            after_busy: false,
            duplicate_of: None,
            refusal_noticed: false,
            discard_failures: 0,
            discard_cancelled_code: false,
        });
        drop(app.select_worktree("/elsewhere".into(), false));
        assert!(!app.workspace.order().any(|id| id == card));
        drop(app.close_offstrip_sign_in(card, false));
        (app, card, source)
    }

    #[test]
    fn an_old_offstrip_close_cannot_retire_or_report_against_a_retried_sign_in() {
        let (mut app, card, source) = offstrip_close_fixture();
        drop(app.select_worktree("/repo".into(), false));
        assert!(app.workspace.order().any(|id| id == card));
        app.retire_ended_terminal(card, 7, None, true);
        assert!(matches!(&app.card_state(card).unwrap().kind,
            CardKind::Terminal(current) if current.id == source.id
                && matches!(current.continuity, TerminalContinuity::RelaunchAvailable { last_exit: Some(_), .. })));
        drop(app.update(Message::RetryCard(card)));
        let CardKind::Terminal(replacement) = &mut app.card_state_mut(card).unwrap().kind else {
            panic!("Retry retains the terminal card")
        };
        assert_ne!(
            replacement.id, source.id,
            "actual Retry creates a new terminal identity"
        );
        assert_eq!(replacement.predecessor, Some(source.id));
        assert_eq!(replacement.launch, source.launch);
        replacement.continuity = TerminalContinuity::DetachedSameBoot {
            host_session_id: crate::model::HostSessionId::new("replacement-host"),
            boot_id: crate::model::BootId::new("original-boot"),
            host_incarnation: crate::model::HostIncarnation::new("original-incarnation"),
        };
        drop(app.select_worktree("/elsewhere".into(), false));
        assert!(!app.workspace.order().any(|id| id == card));
        let replacement = app.card_state(card).unwrap().clone();
        let scopes = app.durable.card_scopes.clone();
        let lifecycle = app
            .lifecycle
            .state(card)
            .map(|(exposure, residency)| (*exposure, residency.clone()));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
        app.status = Some(TransientNotice::warning("replacement is current"));
        for result in [Ok(()), Err("old close failed".into())] {
            let task = app.update(Message::AccountUi(Action::OffstripClosed {
                card,
                requested: false,
                source: Box::new(source.clone()),
                result,
            }));
            assert_eq!(
                task.units(),
                0,
                "no retirement, login check or follow-up task"
            );
            drop(task);
            assert_eq!(app.card_state(card), Some(&replacement));
            assert_eq!(app.durable.card_scopes, scopes);
            assert_eq!(
                app.lifecycle
                    .state(card)
                    .map(|(exposure, residency)| (*exposure, residency.clone())),
                lifecycle
            );
            assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
            assert_eq!(app.account_ui.logins.len(), 1);
            assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Waiting);
            assert!(!app.account_ui.asking_host);
            // Updates hand the pending notice to the notices list; the stale
            // reply adds nothing after it.
            assert_eq!(
                app.notices
                    .recent()
                    .next()
                    .map(|entry| entry.notice.message.as_str()),
                Some("replacement is current")
            );
            assert!(
                !app.notices
                    .recent()
                    .any(|entry| entry.notice.message.contains("old close failed"))
            );
        }
    }

    #[test]
    fn offstrip_close_requires_original_source_but_allows_its_legitimate_exit() {
        for changed in ["proof", "launch", "kind", "closed"] {
            let (mut app, card, source) = offstrip_close_fixture();
            let state = app.card_state_mut(card).unwrap();
            match changed {
                "proof" => {
                    let CardKind::Terminal(current) = &mut state.kind else {
                        unreachable!()
                    };
                    current.continuity = TerminalContinuity::Live {
                        host_session_id: crate::model::HostSessionId::new("different-host"),
                        boot_id: crate::model::BootId::new("original-boot"),
                        host_incarnation: crate::model::HostIncarnation::new(
                            "original-incarnation",
                        ),
                    };
                }
                "launch" => {
                    let CardKind::Terminal(current) = &mut state.kind else {
                        unreachable!()
                    };
                    current.launch.arguments.push("changed-command".into());
                }
                "kind" => state.kind = CardKind::Settings,
                "closed" => {
                    state.existence = Existence::Closed {
                        tombstone: crate::model::Tombstone {
                            operation_id: None,
                            closed_at_unix_ms: 1,
                            reason: None,
                        },
                    }
                }
                _ => unreachable!(),
            }
            let current = app.card_state(card).unwrap().clone();
            app.status = Some(TransientNotice::warning("current state"));
            for result in [Ok(()), Err("stale failure".into())] {
                let task = app.update(Message::AccountUi(Action::OffstripClosed {
                    card,
                    requested: false,
                    source: Box::new(source.clone()),
                    result,
                }));
                assert_eq!(task.units(), 0, "{changed}");
                drop(task);
                assert_eq!(app.card_state(card), Some(&current), "{changed}");
                assert!(!app.account_ui.asking_host, "{changed}");
                assert_eq!(
                    app.notices
                        .recent()
                        .next()
                        .map(|entry| entry.notice.message.as_str()),
                    Some("current state"),
                    "{changed}"
                );
                assert!(
                    !app.notices
                        .recent()
                        .any(|entry| entry.notice.message.contains("stale failure")),
                    "{changed}"
                );
            }
        }
        // A still-original failure remains actionable, without checking logins.
        let (mut app, card, source) = offstrip_close_fixture();
        let task = app.update(Message::AccountUi(Action::OffstripClosed {
            card,
            requested: false,
            source: Box::new(source),
            result: Err("original unavailable".into()),
        }));
        assert_eq!(task.units(), 0);
        drop(task);
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(!app.account_ui.asking_host);
        assert!(
            app.notices
                .recent()
                .any(|entry| entry.notice.message.contains("original unavailable"))
        );
        // An original close acknowledged after returning to its strip must
        // retain the visible card; normal strip close still owns its surface.
        let (mut app, card, source) = offstrip_close_fixture();
        drop(app.select_worktree("/repo".into(), false));
        assert!(app.workspace.order().any(|id| id == card));
        let task = app.update(Message::AccountUi(Action::OffstripClosed {
            card,
            requested: false,
            source: Box::new(source),
            result: Ok(()),
        }));
        drop(task);
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.workspace.order().any(|id| id == card));
        assert!(app.durable.card_scopes.contains_key(&card));
        for ended in ["exited", "relaunch"] {
            let (mut app, card, source) = offstrip_close_fixture();
            let last_exit = crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 42,
            };
            let CardKind::Terminal(current) = &mut app.card_state_mut(card).unwrap().kind else {
                unreachable!()
            };
            current.continuity = if ended == "exited" {
                TerminalContinuity::Exited { last_exit }
            } else {
                TerminalContinuity::RelaunchAvailable {
                    recipe: current.launch.clone(),
                    last_exit: Some(last_exit),
                }
            };
            assert_eq!(current.id, source.id);
            assert_eq!(current.launch, source.launch);
            let task = app.update(Message::AccountUi(Action::OffstripClosed {
                card,
                requested: false,
                source: Box::new(source),
                result: Ok(()),
            }));
            drop(task);
            assert!(
                app.card_state(card)
                    .is_none_or(|state| !state.existence.is_open()),
                "{ended}"
            );
            assert!(!app.durable.card_scopes.contains_key(&card), "{ended}");
            assert!(!app.cards.contains_key(&card), "{ended}");
            assert_eq!(
                app.account_ui.logins[0].phase,
                LoginPhase::Verifying,
                "original exit can settle sign-in"
            );
        }
    }

    #[test]
    fn cancelling_a_sign_in_off_the_strip_that_never_started_retires_it() {
        let mut app = app_in_repo();
        let key = uuid::Uuid::from_u128(22);
        let home = PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string());
        let launch = login_launch(
            &Account::managed(Provider::Claude, key, home.clone()),
            Path::new("/opt/bin/claude"),
            PathBuf::from("/home/reader"),
            false,
        )
        .expect("Claude has a login command");
        let (_, terminal) = app.open_login_terminal(launch, "Sign in".into());
        let card = app
            .durable
            .cards
            .iter()
            .find(
                |card| matches!(&card.kind, CardKind::Terminal(session) if session.id == terminal),
            )
            .map(|card| card.id)
            .expect("the login opens a card");
        app.account_ui.logins.push(Login {
            provider: Provider::Claude,
            key,
            home,
            phase: LoginPhase::Waiting,
            attempts: 0,
            next_check: 0,
            started_at: now_ms(),
            recovered: false,
            after_busy: false,
            duplicate_of: None,
            refusal_noticed: false,
            discard_failures: 0,
            discard_cancelled_code: false,
        });
        let _ = app.select_worktree("/elsewhere".into(), false);
        assert!(!app.workspace.order().any(|id| id == card));

        // No daemon ever hosted it, so nothing needs stopping: the card is
        // retired at once and the sign-in, left without one, is settled.
        let _ = app.update(Message::AccountUi(Action::CancelLogin(key)));
        assert!(
            app.card_state(card)
                .is_none_or(|state| !state.existence.is_open())
        );
        assert_eq!(
            app.account_ui.logins.first().map(|login| login.phase),
            Some(LoginPhase::Verifying)
        );
    }

    #[test]
    fn a_conversation_open_on_a_turned_off_provider_keeps_its_limit_handling() {
        let mut app = context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let other = app.account_ui.add_managed_fixture(Provider::Claude, 1938);
        let current = Account::system(Provider::Claude);
        let now = now_ms();
        app.account_ui
            .account_mut(&current.id())
            .unwrap()
            .usage_for_test()
            .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", now));
        let key = app
            .account_ui
            .account(&other)
            .unwrap()
            .account
            .registry_key()
            .unwrap();
        let identity = app.account_ui.registry.find(key).unwrap().identity();
        let usage = account::claude::parse_usage(
            &serde_json::json!({
                "rate_limits": {"limits": [{"kind": "session", "percent": 20.0}]},
            }),
            now,
        );
        let state = app.account_ui.account_mut(&other).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().identity = Some(identity);
        state.schedule_for_test().succeed(usage.observed_at);
        state.usage_for_test().snapshot = Some(usage);
        assert_eq!(app.automatic_account(&current).unwrap().id(), other);

        for provider in [Provider::Claude, Provider::Codex] {
            let _ = app.update(Message::SettingsChanged {
                field: SettingsField::UseProvider(provider),
                value: "false".into(),
            });
        }
        // Turned off, Claude is offered nowhere, but an automatic conversation
        // still open on it still switches to the account with usage left.
        assert!(!app.account_ui.offers(Provider::Claude));
        assert_eq!(app.automatic_account(&current).unwrap().id(), other);

        // When one reaches its limit, its account is still checked.
        let codex = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &codex);
        assert!(app.probe_account(&codex, Trigger::Focus, now).is_none());
        drop(app.account_limit_reported(Provider::Codex, &recipe));
        assert!(app.account_ui.pending_probe_for_test(&codex).is_some());

        // And while one is open, the provider's other accounts are kept
        // current, so Automatic still has figures to switch by.
        assert!(app.probe_account(&other, Trigger::Manual, now).is_none());
        let session = crate::chat::fresh_session(
            Provider::Claude,
            crate::model::TerminalId::new(),
            "/w".into(),
            &current,
        )
        .unwrap();
        drop(app.insert_chat_card(session, None, None));
        assert!(app.chat_open_on(Provider::Claude));
        assert!(app.probe_account(&other, Trigger::Manual, now).is_some());
    }

    #[test]
    fn a_turned_off_provider_is_neither_listed_offered_nor_checked_until_turned_on() {
        let mut app = context_inspector_test_app(false);
        let muse = Account::system(Provider::Muse).id();
        let state = app.account_ui.account_mut(&muse).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot = Some(UsageSnapshot::state(UsageStatus::Ok, "", NOW));
        assert!(app.account_ui.offers(Provider::Muse));
        assert!(app.chip_lead(Provider::Muse).is_some());
        assert!(table::providers_for_test(&app.account_ui).contains(&Provider::Muse));

        let _ = app.update(Message::SettingsChanged {
            field: SettingsField::UseProvider(Provider::Muse),
            value: "false".into(),
        });
        assert!(!app.settings.uses_provider(Provider::Muse));
        assert!(!app.account_ui.offers(Provider::Muse));
        assert!(app.chip_lead(Provider::Muse).is_none());
        assert!(!table::providers_for_test(&app.account_ui).contains(&Provider::Muse));
        assert_eq!(
            app.account_ui.turned_off().collect::<Vec<_>>(),
            [Provider::Muse]
        );
        assert!(
            app.probe_account(&muse, Trigger::Manual, NOW).is_none(),
            "not even a manual check runs"
        );
        // What it last reported is kept for when it is turned back on.
        assert!(
            app.account_ui
                .account(&muse)
                .unwrap()
                .usage()
                .snapshot
                .is_some()
        );
        // Other providers are untouched.
        assert!(app.account_ui.of(Provider::Claude).count() > 0);

        let _ = app.update(Message::SettingsChanged {
            field: SettingsField::UseProvider(Provider::Muse),
            value: "true".into(),
        });
        assert!(app.settings.uses_provider(Provider::Muse));
        assert!(app.settings.providers.is_empty());
        assert!(app.account_ui.offers(Provider::Muse));
        assert!(table::providers_for_test(&app.account_ui).contains(&Provider::Muse));
        assert_eq!(app.account_ui.turned_off().count(), 0);
    }

    #[test]
    fn device_connections_remain_available_without_provider_accounts() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.accounts.clear();
        assert!(app.status_bar().is_some());
        drop(app.update_device(super::super::device_ui::Action::Menu(true)));
        assert!(app.device_menu_open());
        // Settings change once a press beyond the chooser has closed it; the
        // phone's popover, open by itself, leaves them the reader's.
        drop(app.update(Message::ChromeUi(super::super::chrome_ui::Action::Close)));
        assert!(app.open_chrome_popup_by_itself(super::super::chrome_ui::Popup::Phone));
        drop(app.update(Message::SettingsChanged {
            field: SettingsField::ShowStatusBar,
            value: "false".into(),
        }));
        assert!(app.status_bar().is_none());
        assert_eq!(
            app.chrome_ui.open_popup(),
            None,
            "hiding the bar closes its popover"
        );
        drop(app.update_device(super::super::device_ui::Action::Menu(true)));
        assert!(!app.device_menu_open());
    }

    #[test]
    fn the_status_bar_follows_its_setting_and_hiding_it_closes_the_popover() {
        let mut app = context_inspector_test_app(false);
        let id = signed_out(&mut app);
        assert!(app.status_bar().is_some());
        let _ = app.update(Message::AccountUi(Action::Popover(Some(id.clone()))));
        assert_eq!(app.account_ui.popover.as_ref(), Some(&id));
        // The press on the setting, beyond the popover, closes it first.
        let _ = app.update(Message::ChromeUi(super::super::chrome_ui::Action::Close));
        let _ = app.update(Message::SettingsChanged {
            field: SettingsField::ShowStatusBar,
            value: "false".into(),
        });
        assert!(!app.settings.show_status_bar);
        assert!(app.status_bar().is_none());
        let _ = app.update(Message::AccountUi(Action::Popover(Some(id))));
        assert_eq!(app.account_ui.popover, None, "no hidden chip opens one");
        assert_eq!(app.chrome_ui.open_popup(), None);
    }

    #[test]
    fn a_chip_toggles_its_popover_and_escape_closes_it_first() {
        let mut app = context_inspector_test_app(false);
        let id = signed_out(&mut app);
        let _ = app.update(Message::AccountUi(Action::Popover(Some(id.clone()))));
        assert_eq!(app.account_ui.popover.as_ref(), Some(&id));
        let _ = app.update(Message::AccountUi(Action::Popover(Some(id.clone()))));
        assert_eq!(app.account_ui.popover, None);
        let _ = app.update(Message::AccountUi(Action::Popover(Some(id))));
        // Captured by a focused terminal or not, Escape reaches the popover.
        let _ = app.update(Message::KeyEvent {
            event: escape(),
            captured: true,
        });
        assert_eq!(app.account_ui.popover, None);
        assert!(app.account_key_event(&escape()).is_none());
    }

    /// A chip's popover is a chrome popup: the one popup open at a time,
    /// which a press beyond it or another popup closes, and which closes
    /// once the account it shows goes.
    #[test]
    fn a_chips_popover_is_the_one_chrome_popup() {
        use super::super::chrome_ui::{self, Popup};
        let mut app = context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        let id = signed_out(&mut app);
        let provider = app.account_ui.account(&id).unwrap().account.provider;
        let open = |app: &mut Cagents| {
            let _ = app.update(Message::AccountUi(Action::Popover(Some(id.clone()))));
            assert_eq!(app.chrome_ui.open_popup(), Some(Popup::Account(provider)));
            assert!(app.chrome_ui.is_open(), "it holds the keyboard");
        };
        open(&mut app);
        // Its own actions go on while it holds the keyboard; the Accounts
        // pane's wait, as they do for any chrome popup.
        let _ = app.update(Message::AccountUi(Action::AddMenu(true)));
        assert!(!app.account_ui.table.add_menu, "the pane's menu waits");
        let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
        assert_eq!(app.chrome_ui.open_popup(), Some(Popup::Account(provider)));
        let _ = app.update(Message::ChromeUi(chrome_ui::Action::Close));
        assert_eq!(app.account_ui.popover, None, "a press beyond it closed it");
        open(&mut app);
        let _ = app.update(Message::Device(super::super::device_ui::Action::Menu(true)));
        assert_eq!(app.chrome_ui.open_popup(), Some(Popup::Device));
        assert_eq!(app.account_ui.popover, None, "the chooser took its place");
        // A press on the chip, beyond the chooser, closes it first.
        let _ = app.update(Message::ChromeUi(chrome_ui::Action::Close));
        open(&mut app);
        assert_eq!(app.chrome_ui.open_popup(), Some(Popup::Account(provider)));
        app.account_ui.accounts.clear();
        let _ = app.update(Message::AccountUi(Action::SaveLive));
        assert_eq!(app.chrome_ui.open_popup(), None, "its account went");
    }

    #[test]
    fn the_popover_selects_another_account_as_the_provider_default() {
        let mut app = context_inspector_test_app(false);
        let system = signed_out(&mut app);
        let managed = app.account_ui.add_managed_fixture(Provider::Claude, 3);
        assert_eq!(app.default_account(Provider::Claude).id(), system);
        let _ = app.update(Message::AccountUi(Action::Popover(Some(system))));
        let _ = app.update(Message::AccountUi(Action::ShowAccount(managed.clone())));
        assert_eq!(app.account_ui.popover.as_ref(), Some(&managed));
        assert_eq!(app.default_account(Provider::Claude).id(), managed);
        assert!(app.status_bar().is_some());
    }

    #[test]
    fn the_pop_out_opens_one_accounts_pane_and_closes_the_popover() {
        let mut app = context_inspector_test_app(false);
        let id = signed_out(&mut app);
        let _ = app.update(Message::AccountUi(Action::Popover(Some(id))));
        let _ = app.update(Message::AccountUi(Action::OpenPane));
        let pane = app
            .utility_card(&CardKind::Accounts)
            .expect("the pop-out opens the Accounts pane");
        assert_eq!(app.account_ui.popover, None);
        assert!(matches!(app.cards.get(&pane), Some(CardRuntime::Accounts)));
        let _ = app.update(Message::AccountUi(Action::OpenPane));
        assert_eq!(app.utility_card(&CardKind::Accounts), Some(pane));
        assert_eq!(
            app.durable
                .cards
                .iter()
                .filter(|card| card.existence.is_open() && card.kind == CardKind::Accounts)
                .count(),
            1
        );
        // The pane renders at any width without panicking.
        let _ = app.accounts_pane();
    }

    /// Links a Codex home per login, each registered as signed in to it.
    fn linked_logins(
        app: &mut Cagents,
        directory: &Path,
        logins: &[&str],
    ) -> Vec<(uuid::Uuid, AccountId)> {
        let mut registry = app.account_ui.registry.clone();
        let accounts = logins
            .iter()
            .enumerate()
            .map(|(index, email)| {
                let home = directory.join(format!("home-{index}"));
                std::fs::create_dir(&home).unwrap();
                let key = uuid::Uuid::new_v4();
                registry
                    .link(Provider::Codex, key, home.clone(), None, None, 1)
                    .unwrap();
                registry.observe_identity(
                    key,
                    &Identity {
                        email: Some((*email).into()),
                        ..Identity::default()
                    },
                );
                (key, Account::linked(Provider::Codex, key, home).id())
            })
            .collect();
        app.account_ui.set_registry(registry);
        accounts
    }

    fn signed_in_as(app: &mut Cagents, id: &AccountId, email: &str) -> Message {
        let ticket = app.account_ui.begin_probe_for_test(id, Trigger::Focus, NOW);
        let refreshed = ticket.refresh_profile();
        Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: Some(Identity {
                    email: Some(email.into()),
                    ..Identity::default()
                }),
                snapshot: Box::new(UsageSnapshot::state(UsageStatus::Ok, "", NOW)),
            },
            refreshed,
        )))
    }

    fn accept_reported_login(app: &mut Cagents, id: &AccountId) {
        let action = app
            .account_ui
            .reported_login_action(app.account_ui.account(id).unwrap())
            .unwrap();
        let _ = app.update(Message::AccountUi(action));
    }

    #[test]
    fn stale_account_home_replies_cannot_update_or_open_a_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (_, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let original = app.account_ui.account(&id).unwrap().account.clone();
        let stale_probe = signed_in_as(&mut app, &id, "wrong@example.com");
        let old_owner = app.account_ui.account(&id).unwrap().owner;
        app.account_ui.preparing_logins.insert(old_owner);
        app.account_ui.preparing_browser_login = Some(old_owner);
        let key = original.registry_key().unwrap();
        let home_a = original.resolved_home().unwrap().to_path_buf();
        let home_b = directory.path().join("replacement");
        std::fs::create_dir(&home_b).unwrap();
        for home in [home_b, home_a] {
            let mut registry = app.account_ui.registry.clone();
            registry.unregister(key);
            registry
                .link(Provider::Codex, key, home, None, None, 2)
                .unwrap();
            app.account_ui.set_registry(registry);
        }
        // Even A→B→A is a different owner; path equality alone would accept the old reply.
        let owner = app.account_ui.account(&id).unwrap().owner;
        assert_ne!(owner, old_owner);
        app.account_ui.preparing_logins.insert(owner);
        let now = app.account_ui.now_ms;
        let cards = app.durable.cards.len();
        let _ = app.update(stale_probe);
        assert_eq!(app.account_ui.now_ms, now);
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .identity
                .is_none()
        );
        let _ = app.update(Message::AccountUi(Action::LoginReady {
            owner: old_owner,
            id: id.clone(),
            provider: Provider::Codex,
            device: false,
            program: Err("stale failure".into()),
        }));
        assert!(app.status.is_none());
        assert_eq!(app.durable.cards.len(), cards);
        assert!(app.account_sign_in_running(&original));
        assert!(app.account_ui.preparing_logins.contains(&owner));
        assert!(!app.account_ui.preparing_logins.contains(&old_owner));
        assert!(app.account_ui.preparing_browser_login.is_none());
        let _ = app.update(Message::AccountUi(Action::RemoteLogin(
            id.clone(),
            old_owner,
            Err("stale remote failure".into()),
        )));
        assert!(app.status.is_none());
        assert_eq!(app.durable.cards.len(), cards);
    }

    #[test]
    fn a_pre_login_probe_cannot_confirm_a_later_sign_in_intent() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let reply = signed_in_as(&mut app, &id, "work@example.com");
        let _ = app.update(reply);
        let old_owner = app.account_ui.probe_owner(&id).unwrap();
        let old_reply = signed_in_as(&mut app, &id, "other@example.com");
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .schedule_for_test()
            .start(Trigger::Focus, now_ms());
        let _ = app.open_login(&id, Provider::Codex, true, Ok("/tools/codex".into()));
        let state = app.account_ui.account(&id).unwrap();
        assert_ne!(state.owner, old_owner);
        assert!(!state.schedule().in_flight(now_ms()));
        assert!(state.schedule().awaiting_login(now_ms()));
        let _ = app.update(old_reply);
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.usage().identity.as_ref().unwrap().email.as_deref(),
            Some("work@example.com")
        );
        assert!(state.schedule().awaiting_login(now_ms()));
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("work@example.com")
        );
        let reply = signed_in_as(&mut app, &id, "other@example.com");
        let _ = app.update(reply);
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("work@example.com")
        );
        accept_reported_login(&mut app, &id);
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("other@example.com")
        );
    }

    #[test]
    fn sign_in_preparation_blocks_duplicates_and_releases_only_its_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (_, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let account = app.account_ui.account(&id).unwrap().account.clone();
        let owner = app.account_ui.probe_owner(&id).unwrap();
        let _ = app.sign_in(id.clone(), true);
        assert!(app.account_sign_in_running(&account));
        assert!(app.account_ui.preparing_logins.contains(&owner));
        let cards = app.durable.cards.len();
        let _ = app.sign_in(id.clone(), true);
        assert_eq!(app.durable.cards.len(), cards);
        assert_eq!(app.account_ui.preparing_logins.len(), 1);
        // Another Add-account callback reservation is unrelated to this ready reply.
        app.account_ui.browser_preparing = true;
        let _ = app.update(Message::AccountUi(Action::LoginReady {
            owner,
            id,
            provider: Provider::Codex,
            device: true,
            program: Err("CLI unavailable".into()),
        }));
        assert!(!app.account_sign_in_running(&account));
        assert!(app.account_ui.browser_preparing);
    }

    /// Opens `id`'s sign-in terminal through the update that receives its
    /// prepared CLI, returning the terminal's card.
    fn sign_in_through_update(app: &mut Cagents, id: &AccountId) -> CardId {
        let owner = app.account_ui.probe_owner(id).unwrap();
        let _ = app.sign_in(id.clone(), true);
        let cards: BTreeSet<CardId> = app.durable.cards.iter().map(|card| card.id).collect();
        let _ = app.update(Message::AccountUi(Action::LoginReady {
            owner,
            id: id.clone(),
            provider: Provider::Codex,
            device: true,
            program: Ok(("/tools/codex".into(), None)),
        }));
        let card = app
            .durable
            .cards
            .iter()
            .find(|card| !cards.contains(&card.id))
            .expect("the sign-in opened a terminal")
            .id;
        assert!(!app.account_ui.preparing_logins.contains(&owner));
        card
    }

    /// Ends an update whose handler returns before owing a projection, so
    /// only what every update runs at its end can bring the index up.
    fn end_bare_update(app: &mut Cagents) {
        assert!(app.transient_work_close.is_none());
        let _ = app.update(Message::ReturnToDeviceBeforeClose);
    }

    /// Asks after `account`'s sign-in before the update that changed what it
    /// reads has ended, which passes over the cards rather than trust the
    /// index.
    fn running_mid_update(app: &Cagents, account: &Account) -> bool {
        let scans = sign_in_scans();
        let running = app.account_sign_in_running(account);
        assert_eq!(sign_in_scans(), scans + 1, "the stale index was not read");
        running
    }

    /// A frame asks after an account's sign-in on every draw. Once the update
    /// that opened it ends, the answer is looked up: no pass over the cards
    /// and no account's home resolved, for the account signing in or another.
    #[test]
    fn a_frame_looks_up_a_running_sign_in_without_scanning_the_cards() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let mut logins = linked_logins(
            &mut app,
            directory.path(),
            &["work@example.com", "home@example.com"],
        );
        let (_, other) = logins.pop().unwrap();
        let (_, id) = logins.pop().unwrap();
        let account = app.account_ui.account(&id).unwrap().account.clone();
        let other = app.account_ui.account(&other).unwrap().account.clone();
        sign_in_through_update(&mut app, &id);

        let (scans, homes) = (sign_in_scans(), home_resolutions());
        for _ in 0..3 {
            assert!(app.account_sign_in_running(&account));
            assert!(!app.account_sign_in_running(&other));
        }
        assert_eq!(sign_in_scans(), scans, "a frame passes over no card");
        assert_eq!(
            home_resolutions(),
            homes,
            "a frame resolves no account's home"
        );
    }

    /// The index follows its terminal: opening the sign-in, its process
    /// ending, a relaunch, and the terminal's close each show from the end of
    /// the update that made them. A failed runtime stops the sign-in at once.
    #[test]
    fn the_sign_in_index_follows_its_terminal_opening_ending_and_closing() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (_, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let account = app.account_ui.account(&id).unwrap().account.clone();
        // Read from the index, never from a fallback pass over the cards.
        let running = |app: &Cagents| {
            let scans = sign_in_scans();
            let running = app.account_sign_in_running(&account);
            assert_eq!(sign_in_scans(), scans, "the index was current");
            running
        };
        end_bare_update(&mut app);
        assert!(!running(&app));

        let card = sign_in_through_update(&mut app, &id);
        assert!(running(&app), "opening the sign-in");

        let fresh = match &app.card_state(card).unwrap().kind {
            CardKind::Terminal(session) => session.clone(),
            _ => unreachable!(),
        };
        app.retire_ended_terminal(card, 1, None, false);
        assert!(!running_mid_update(&app, &account));
        end_bare_update(&mut app);
        assert!(!running(&app), "its process ending");

        app.card_state_mut(card).unwrap().kind = CardKind::Terminal(fresh);
        assert!(running_mid_update(&app, &account));
        end_bare_update(&mut app);
        assert!(running(&app), "a relaunch that started");

        let runtime = app.cards.remove(&card);
        app.cards.insert(card, CardRuntime::Failed("gone".into()));
        assert!(!running(&app), "a failed runtime, without an update");
        match runtime {
            Some(runtime) => app.cards.insert(card, runtime),
            None => app.cards.remove(&card),
        };
        assert!(running(&app));

        // Closing a running terminal waits on the daemon, so until it confirms
        // the sign-in runs on.
        let _ = app.close_card_unasked(card);
        end_bare_update(&mut app);
        assert!(running(&app), "a close the daemon has not confirmed");
        // Every close that lands retires the durable card.
        app.card_state_mut(card).unwrap().existence =
            super::super::project_ui::removed_existence("closed by user");
        assert!(!running_mid_update(&app, &account));
        end_bare_update(&mut app);
        assert!(!running(&app), "closing the terminal");
    }

    /// Accounts that change under a running sign-in are matched again: the
    /// index follows the account list, not the one it was built against.
    #[test]
    fn a_running_sign_in_is_matched_again_when_its_account_changes() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let original = app.account_ui.account(&id).unwrap().account.clone();
        sign_in_through_update(&mut app, &id);
        assert!(app.account_sign_in_running(&original));

        let elsewhere = directory.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let mut registry = app.account_ui.registry.clone();
        registry.unregister(key);
        registry
            .link(Provider::Codex, key, elsewhere, None, None, 2)
            .unwrap();
        app.account_ui.set_registry(registry);
        let moved = app.account_ui.account(&id).unwrap().account.clone();
        assert_ne!(moved, original);
        assert!(!running_mid_update(&app, &moved));
        assert!(running_mid_update(&app, &original));
        end_bare_update(&mut app);
        let scans = sign_in_scans();
        assert!(
            !app.account_sign_in_running(&moved),
            "the terminal signs in to the old home, not the account's new one"
        );
        assert!(
            app.account_sign_in_running(&original),
            "an unlisted account is still asked"
        );
        assert_eq!(sign_in_scans(), scans);
    }

    #[test]
    fn accepting_a_reported_login_requires_current_owner_identity_and_registry() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (key, id) = linked_logins(&mut app, directory.path(), &["expected@example.com"])
            .pop()
            .unwrap();
        let reply = signed_in_as(&mut app, &id, "actual@example.com");
        let _ = app.update(reply);
        let account = app.account_ui.account(&id).unwrap().account.clone();
        assert!(app.account_login_change(&account).is_some());
        let captured = app
            .account_ui
            .reported_login_action(app.account_ui.account(&id).unwrap())
            .unwrap();
        assert!(captured.blocked_while_modal());
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .begin_sign_in(now_ms());
        let _ = app.update(Message::AccountUi(captured));
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("expected@example.com")
        );
        let captured = app
            .account_ui
            .reported_login_action(app.account_ui.account(&id).unwrap())
            .unwrap();
        let reply = signed_in_as(&mut app, &id, "latest@example.com");
        let _ = app.update(reply);
        let _ = app.update(Message::AccountUi(captured));
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("expected@example.com")
        );
        let captured = app
            .account_ui
            .reported_login_action(app.account_ui.account(&id).unwrap())
            .unwrap();
        let mut changed = app.account_ui.registry.clone();
        changed.set_label(&account, Some("Changed elsewhere".into()));
        app.account_ui.set_registry(changed);
        let _ = app.update(Message::AccountUi(captured));
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("expected@example.com")
        );
        // The blocking save closure checks again against durable metadata.
        let expected = app.account_ui.registry.find(key).unwrap().clone();
        let identity = app
            .account_ui
            .account(&id)
            .unwrap()
            .usage()
            .identity
            .clone()
            .unwrap();
        let mut durable = app.account_ui.registry.clone();
        durable.set_label(&account, Some("A later rename".into()));
        adopt_reported_login(&mut durable, &expected, &identity);
        assert_eq!(
            durable.find(key).unwrap().email.as_deref(),
            Some("expected@example.com")
        );
        accept_reported_login(&mut app, &id);
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("latest@example.com")
        );
        assert!(app.account_login_change(&account).is_none());
    }

    #[test]
    fn evidence_address_aliases_are_task_local_and_preserve_fixture_addresses() {
        let display = AddressDisplay::Aliased([1; blake3::KEY_LEN]);
        let email = "customer@example.com";
        let alias = display.address(email);
        assert!(alias.starts_with("Account "));
        assert_eq!(alias, display.address(" CUSTOMER@EXAMPLE.COM "));
        assert_ne!(alias, display.address("another@example.com"));
        assert_eq!(
            display.text("Work (customer@example.com) or fixture@invalid"),
            format!("Work ({alias}) or fixture@invalid"),
        );
        assert_eq!(
            display.path("/linked/customer@example.com/home"),
            format!("/linked/{alias}/home"),
        );
        assert_ne!(
            alias,
            AddressDisplay::Aliased([2; blake3::KEY_LEN]).address(email)
        );
        assert_eq!(AddressDisplay::Original.address(email), email);
        assert!(!AddressDisplay::Hidden.address(email).contains(email));
        for fixture in [
            "fixture@example.test",
            "fixture@invalid",
            "fixture@host.EXAMPLE",
            "fixture@localhost",
            r#""Fixture @ work"@example.test"#,
            "$fixture@invalid",
        ] {
            assert_eq!(display.address(fixture), fixture);
            assert_eq!(AddressDisplay::Hidden.address(fixture), fixture);
            let label = format!("Work ({fixture})");
            assert_eq!(display.text(&label), label);
            assert_eq!(AddressDisplay::Hidden.text(&label), label);
        }
    }

    #[test]
    fn evidence_embedded_mailboxes_use_the_standalone_alias() {
        let display = AddressDisplay::Aliased([1; blake3::KEY_LEN]);
        for mailbox in [
            r#""Sample @ work"@example.com"#,
            r#""An escaped \"quote\" and \\ slash"@example.com"#,
            "$sample@example.com",
            "!#$%&'*+-/=?^_~sample@example.com",
            "♥sample·work@example.com",
            "sample@[IPv6:2001:db8::1]",
        ] {
            let label = format!("Work <{mailbox}>, fixture@example.test");
            assert_eq!(
                display.text(&label),
                format!("Work <{}>, fixture@example.test", display.address(mailbox)),
            );
            assert_eq!(
                AddressDisplay::Hidden.text(&label),
                "Work <Account identity hidden>, fixture@example.test",
            );
            assert_eq!(AddressDisplay::Original.text(&label), label);
        }
    }

    #[test]
    fn evidence_login_conflict_uses_aliases_for_display_and_real_identities_for_actions() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        app.account_ui.alias_addresses_for_test();
        let expected = "expected@example.com";
        let reported = "actual@example.com";
        let (key, id) = linked_logins(&mut app, directory.path(), &[expected])
            .pop()
            .unwrap();

        let reply = signed_in_as(&mut app, &id, reported);
        let _ = app.update(reply);
        let state = app.account_ui.account(&id).unwrap();
        let expected_alias = app.account_ui.display_address(expected).into_owned();
        let reported_alias = app.account_ui.display_address(reported).into_owned();
        assert_eq!(
            app.account_label(&id).as_deref(),
            Some(expected_alias.as_str())
        );
        assert_eq!(
            app.account_ui.login_conflict(state),
            Some(LoginConflict::Changed {
                added_as: expected_alias.clone(),
                now: reported_alias.clone(),
            }),
        );
        assert_eq!(
            app.account_ui.reported_login_label(state),
            format!("Use {reported_alias} for this account"),
        );
        match app.account_ui.reported_login_action(state).unwrap() {
            Action::UseReportedLogin {
                identity,
                expected: registration,
                ..
            } => {
                assert_eq!(identity.email.as_deref(), Some(reported));
                assert_eq!(registration.email.as_deref(), Some(expected));
                assert_eq!(registration.key, key);
            }
            _ => panic!("expected the reported login action"),
        }

        let disputed = "other@example.com";
        let other_alias = app.account_ui.display_address(disputed).into_owned();
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .identity
            .as_mut()
            .unwrap()
            .disputed_by = Some(disputed.into());
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            app.account_label(&id).as_deref(),
            Some(format!("{expected_alias} or {other_alias}").as_str()),
        );
        assert_eq!(
            app.account_ui.login_conflict(state),
            Some(LoginConflict::Disputed {
                reported: reported_alias,
                other: other_alias,
            }),
        );
    }

    #[test]
    fn a_linked_login_is_named_by_its_home_only_beside_another_with_its_address() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let logins = linked_logins(
            &mut app,
            directory.path(),
            &[
                "shared@example.com",
                "shared@example.com",
                "own@example.com",
            ],
        );
        let name = |index: usize| {
            app.account_ui
                .display_name(app.account_ui.account(&logins[index].1).unwrap())
        };
        assert_eq!(name(0), "home-0 · shared@example.com");
        assert_eq!(name(1), "home-1 · shared@example.com");
        assert_eq!(name(2), "own@example.com");
    }

    #[test]
    fn account_conflict_presentation_distinguishes_origin_and_expected_login() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (_, id) = linked_logins(&mut app, directory.path(), &["expected@example.com"])
            .pop()
            .unwrap();
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .present = false;
        let unavailable = app.account_ui.account(&id).unwrap();
        assert!(!unavailable.usage().present);
        assert!(app.account_ui.shown_in_switcher(unavailable));
        let reply = signed_in_as(&mut app, &id, "actual@example.com");
        let _ = app.update(reply);
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            app.account_ui.account_origin(state).as_deref(),
            Some("Linked account")
        );
        assert!(app.account_ui.shown_in_switcher(state));
        let system = AccountState::new(Account::system(Provider::Codex));
        // The CLI's own login is named by its address, so no line beneath
        // it says where it lives.
        assert_eq!(app.account_ui.account_origin(&system), None);
        // The address alone names a linked login the provider has only
        // once.
        assert_eq!(app.account_ui.display_name(state), "expected@example.com");
        let conflict = app.account_ui.login_conflict(state).unwrap();
        assert_eq!(conflict.label(), "Login changed");
        assert!(conflict.detail().contains("Added as expected@example.com"));
        assert!(
            conflict
                .detail()
                .contains("signed in to actual@example.com")
        );
        let previous = app.account_ui.registry.clone();
        let _ = app.update(Message::AccountUi(Action::SetDefault(id.clone())));
        assert_eq!(app.account_ui.registry, previous);
        let _ = app.update(Message::AccountUi(Action::ShowAccount(id)));
        assert_eq!(app.account_ui.registry, previous);
    }

    #[test]
    fn a_home_signed_in_to_another_login_is_flagged_rather_than_renamed() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let reply = signed_in_as(&mut app, &id, "work@example.com");
        let _ = app.update(reply);
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(app.account_ui.login_conflict(state), None);

        // Something replaced the credentials in its home.
        let reply = signed_in_as(&mut app, &id, "personal@example.com");
        let _ = app.update(reply);
        let recorded = |app: &Cagents| {
            app.account_ui
                .registry
                .find(key)
                .unwrap()
                .email
                .clone()
                .unwrap()
        };
        assert_eq!(recorded(&app), "work@example.com");
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            app.account_ui.login_conflict(state),
            Some(LoginConflict::Changed {
                added_as: "work@example.com".into(),
                now: "personal@example.com".into(),
            })
        );
        assert!(
            app.account_ui
                .display_name(state)
                .ends_with("work@example.com")
        );
        assert_eq!(login_changes_noticed(&app), 1, "reported, not absorbed");
        // Once per change, not on every probe.
        let reply = signed_in_as(&mut app, &id, "personal@example.com");
        let _ = app.update(reply);
        assert_eq!(login_changes_noticed(&app), 1);
        assert_eq!(recorded(&app), "work@example.com");

        // Signing the account in again is the reader choosing its login -
        // but an answer from before that sign-in finished is still the
        // replaced login, and chooses nothing.
        let sign_in_again = |app: &mut Cagents| {
            let state = app.account_ui.account_mut(&id).unwrap();
            state.schedule_for_test().await_login(now_ms());
            state.probe.set_signing_in_from_for_test();
        };
        sign_in_again(&mut app);
        let reply = signed_in_as(&mut app, &id, "personal@example.com");
        let _ = app.update(reply);
        assert_eq!(recorded(&app), "work@example.com");
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .awaiting_login(now_ms()),
            "the sign-in is still watched for"
        );
        // Signed back in to the login it was added with: nothing to adopt.
        let reply = signed_in_as(&mut app, &id, "work@example.com");
        let _ = app.update(reply);
        assert_eq!(recorded(&app), "work@example.com");
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(app.account_ui.login_conflict(state), None);
        assert!(!state.schedule().awaiting_login(now_ms()));
        // A different login after sign-in still requires explicit acceptance.
        sign_in_again(&mut app);
        let reply = signed_in_as(&mut app, &id, "new@example.com");
        let _ = app.update(reply);
        assert_eq!(recorded(&app), "work@example.com");
        accept_reported_login(&mut app, &id);
        assert_eq!(recorded(&app), "new@example.com");
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(app.account_ui.login_conflict(state), None);
    }

    #[test]
    fn signing_a_signed_out_account_back_in_to_its_login_ends_the_watch() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let reply = signed_in_as(&mut app, &id, "work@example.com");
        let _ = app.update(reply);
        // Its token expired: signed out, still the account it was.
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: None,
                snapshot: Box::new(UsageSnapshot::state(UsageStatus::NeedsLogin, "", NOW)),
            },
            false,
        ))));
        let state = app.account_ui.account_mut(&id).unwrap();
        assert_eq!(
            state
                .usage()
                .identity
                .as_ref()
                .and_then(|identity| identity.email.as_deref()),
            Some("work@example.com")
        );
        state.schedule_for_test().await_login(now_ms());
        state.probe.set_signing_in_from_for_test();

        // Signed back in to the same login: the sign-in is over.
        let reply = signed_in_as(&mut app, &id, "work@example.com");
        let _ = app.update(reply);
        let state = app.account_ui.account(&id).unwrap();
        assert!(!state.schedule().awaiting_login(now_ms()));
        assert_eq!(state.probe.signing_in_from_for_test(), None);
        assert_eq!(app.account_ui.login_conflict(state), None);

        // A login that replaces it afterwards is reported, not adopted.
        let reply = signed_in_as(&mut app, &id, "personal@example.com");
        let _ = app.update(reply);
        assert_eq!(
            app.account_ui.registry.find(key).unwrap().email.as_deref(),
            Some("work@example.com")
        );
        assert_eq!(login_changes_noticed(&app), 1);
        let reply = signed_in_as(&mut app, &id, "personal@example.com");
        let _ = app.update(reply);
        assert_eq!(login_changes_noticed(&app), 1, "once per login");
        // Replaced again, by yet another login: that is a change of its own.
        let reply = signed_in_as(&mut app, &id, "other@example.com");
        let _ = app.update(reply);
        assert_eq!(login_changes_noticed(&app), 2);
    }

    fn login_changes_noticed(app: &Cagents) -> usize {
        app.notices
            .entries
            .iter()
            .filter(|entry| {
                entry
                    .notice
                    .message
                    .contains("signed in to a different login")
            })
            .count()
    }

    #[test]
    fn a_login_change_is_confirmed_against_the_registry_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        app.account_ui.store = Some(Store::at(directory.path().join("registry")));
        let (key, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let reply = signed_in_as(&mut app, &id, "work@example.com");
        let _ = app.update(reply);
        let changed = Identity {
            email: Some("personal@example.com".into()),
            ..Identity::default()
        };

        // Another window signed it in to the login it now reports: the
        // registry it saved says so, and there is nothing to report.
        let reply = signed_in_as(&mut app, &id, "personal@example.com");
        let _ = app.update(reply);
        assert_eq!(
            login_changes_noticed(&app),
            0,
            "reported only once confirmed"
        );
        let mut adopted = app.account_ui.registry.clone();
        adopted.adopt_identity(key, &changed);
        let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(adopted))));
        assert_eq!(login_changes_noticed(&app), 0);
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(app.account_ui.login_conflict(state), None);

        // Replaced behind every window's back: the registry still records
        // the login it was last signed in to, so the change is reported -
        // once, however many probes answer while the registry is read.
        let reply = signed_in_as(&mut app, &id, "other@example.com");
        let _ = app.update(reply);
        let reply = signed_in_as(&mut app, &id, "other@example.com");
        let _ = app.update(reply);
        assert_eq!(app.account_ui.login_changes_unconfirmed.len(), 1);
        let on_disk = app.account_ui.registry.clone();
        let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(on_disk))));
        assert_eq!(login_changes_noticed(&app), 1);
        let reply = signed_in_as(&mut app, &id, "other@example.com");
        let _ = app.update(reply);
        assert_eq!(login_changes_noticed(&app), 1);
    }

    #[test]
    fn a_login_change_the_registry_cannot_confirm_is_still_reported() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        app.account_ui.store = Some(Store::at(directory.path().join("registry")));
        let (_, id) = linked_logins(&mut app, directory.path(), &["work@example.com"])
            .pop()
            .unwrap();
        let reply = signed_in_as(&mut app, &id, "work@example.com");
        let _ = app.update(reply);
        let reply = signed_in_as(&mut app, &id, "personal@example.com");
        let _ = app.update(reply);
        assert_eq!(login_changes_noticed(&app), 0);
        let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Err(
            "unreadable".into(),
        ))));
        assert_eq!(login_changes_noticed(&app), 1);
        assert!(app.account_ui.login_changes_unconfirmed.is_empty());
    }

    #[test]
    fn two_homes_signed_in_to_one_login_are_both_flagged() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let accounts = linked_logins(
            &mut app,
            directory.path(),
            &["one@example.com", "two@example.com"],
        );
        for (_, id) in &accounts {
            let reply = signed_in_as(&mut app, id, "one@example.com");
            let _ = app.update(reply);
        }
        let state = |index: usize| app.account_ui.account(&accounts[index].1).unwrap();
        // The second home was added as another login: that is the louder
        // problem, and the one to name.
        assert!(matches!(
            app.account_ui.login_conflict(state(1)),
            Some(LoginConflict::Changed { .. })
        ));
        assert!(app.account_ui.duplicate_to_keep(state(0)).is_none());
        assert!(app.account_ui.duplicate_to_keep(state(1)).is_none());
        assert_eq!(
            app.account_ui.login_conflict(state(0)),
            Some(LoginConflict::SameLogin {
                with: app.account_ui.display_name(state(1)),
            })
        );
        // The pane renders the flags without panicking.
        let _ = app.accounts_pane();
    }

    /// The answer a probe of `id` gives: `identity`, with a weekly allowance
    /// that resets at `weekly_reset`, in Unix seconds.
    fn probe_answered(
        app: &mut Cagents,
        id: &AccountId,
        identity: Identity,
        weekly_reset: Option<i64>,
    ) -> Message {
        let ticket = app.account_ui.begin_probe_for_test(id, Trigger::Focus, NOW);
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
        snapshot.detail = None;
        snapshot.windows = weekly_reset
            .map(|resets_at| UsageWindow {
                key: "weekly_all".into(),
                kind: account::WindowKind::Weekly,
                label: "Weekly".into(),
                used: 0.1,
                resets_at: Some(resets_at),
                span_secs: Some(7 * 86_400),
                binding: false,
            })
            .into_iter()
            .collect();
        Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: Some(identity),
                snapshot: Box::new(snapshot),
            },
            false,
        )))
    }

    fn email(address: &str) -> Identity {
        Identity {
            email: Some(address.into()),
            ..Identity::default()
        }
    }

    #[test]
    fn a_login_whose_records_disagree_is_an_identity_conflict_and_never_a_duplicate() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let accounts = linked_logins(
            &mut app,
            directory.path(),
            &["same@example.com", "same@example.com"],
        );
        let disputed = Identity {
            disputed_by: Some("other@example.com".into()),
            ..email("same@example.com")
        };
        let reply = probe_answered(&mut app, &accounts[0].1, disputed, None);
        let _ = app.update(reply);
        let reply = probe_answered(&mut app, &accounts[1].1, email("same@example.com"), None);
        let _ = app.update(reply);
        let state = |index: usize| app.account_ui.account(&accounts[index].1).unwrap();
        assert_eq!(
            app.account_ui.login_conflict(state(0)),
            Some(LoginConflict::Disputed {
                reported: "same@example.com".into(),
                other: "other@example.com".into(),
            })
        );
        // Both names it might be are shown wherever the account is offered;
        // its own row lists the other beneath the address it reports.
        assert!(
            app.account_ui
                .display_name(state(0))
                .ends_with("same@example.com or other@example.com")
        );
        // The row reporting the same login is not taken for its duplicate.
        assert_eq!(
            app.account_ui.login_conflict(state(1)),
            Some(LoginConflict::Contradicted {
                with: app.account_ui.referred_name(state(0)),
                because: Contradiction::Disputed,
            })
        );
        // The other row's message names it by the address it reports; its
        // own message names both.
        let with = app.account_ui.referred_name(state(0));
        assert!(with.ends_with("same@example.com") && !with.contains(" or "));
        assert!(
            app.account_ui
                .login_conflict(state(1))
                .unwrap()
                .detail()
                .starts_with(&format!("Reports the same login as {with}, whose records"))
        );
        for index in [0, 1] {
            assert_eq!(
                app.account_ui.login_conflict(state(index)).unwrap().label(),
                "Identity conflict"
            );
            assert!(app.account_ui.duplicate_to_keep(state(index)).is_none());
        }
        let _ = app.accounts_pane();
    }

    #[test]
    fn one_login_reported_by_homes_with_separate_weekly_limits_is_an_identity_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let now = (NOW / 1000) as i64;
        for (second_reset, separate) in [
            (now + 5 * 86_400, true),
            // Rounded, or reported a moment apart: still one allowance.
            (now + 2 * 86_400 + 1_800, false),
        ] {
            let mut app = context_inspector_test_app(false);
            let root = directory.path().join(second_reset.to_string());
            std::fs::create_dir_all(&root).unwrap();
            let accounts =
                linked_logins(&mut app, &root, &["same@example.com", "same@example.com"]);
            let reply = probe_answered(
                &mut app,
                &accounts[0].1,
                email("same@example.com"),
                Some(now + 2 * 86_400),
            );
            let _ = app.update(reply);
            let reply = probe_answered(
                &mut app,
                &accounts[1].1,
                email("same@example.com"),
                Some(second_reset),
            );
            let _ = app.update(reply);
            app.account_ui.now_ms = NOW;
            let state = |index: usize| app.account_ui.account(&accounts[index].1).unwrap();
            let with = app.account_ui.referred_name(state(0));
            if separate {
                assert_eq!(
                    app.account_ui.login_conflict(state(1)),
                    Some(LoginConflict::Contradicted {
                        with,
                        because: Contradiction::SeparateAllowances,
                    })
                );
                assert!(app.account_ui.duplicate_to_keep(state(1)).is_none());
            } else {
                assert_eq!(
                    app.account_ui.login_conflict(state(1)),
                    Some(LoginConflict::SameLogin { with })
                );
                assert!(app.account_ui.duplicate_to_keep(state(1)).is_some());
            }
        }
    }

    #[test]
    fn an_accounts_file_written_from_scratch_replaces_the_one_the_window_held() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("registry"));
        let mut app = context_inspector_test_app(false);
        for name in ["one", "two", "three"] {
            store
                .update(|registry| {
                    registry.set_label(&Account::system(Provider::Codex), Some(name.into()))
                })
                .unwrap();
        }
        let held = store.load().unwrap();
        app.account_ui.set_registry(held.clone());
        assert_eq!(app.account_ui.registry.revision(), 3);
        let (earlier, ()) = store
            .update(|registry| {
                registry.set_label(&Account::system(Provider::Codex), Some("four".into()))
            })
            .unwrap();
        // An older copy of the same file, answered late, is left alone.
        app.account_ui.set_registry(earlier.clone());
        app.account_ui.set_registry(held.clone());
        assert_eq!(app.account_ui.registry, earlier);

        // The file is lost and written again from scratch, at a revision
        // below the one the window holds.
        let path = directory.path().join("registry").join("accounts.toml");
        std::fs::remove_file(&path).unwrap();
        let (replaced, ()) = store
            .update(|registry| {
                registry.set_label(&Account::system(Provider::Codex), Some("again".into()))
            })
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        let replaced_copy = store.load().unwrap();
        assert!(replaced.revision() < earlier.revision());
        app.account_ui.set_registry(replaced_copy.clone());
        assert_eq!(app.account_ui.registry, replaced_copy);
        assert_eq!(
            app.account_ui
                .registry
                .label(&Account::system(Provider::Codex)),
            Some("again")
        );
    }

    #[test]
    fn archiving_a_duplicate_keeps_existing_session_resolution() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let accounts = linked_logins(
            &mut app,
            directory.path(),
            &["same@example.com", "same@example.com"],
        );
        for (_, id) in &accounts {
            let reply = signed_in_as(&mut app, id, "same@example.com");
            let _ = app.update(reply);
        }
        let (_, duplicate) = &accounts[1];
        let home = app
            .account_ui
            .account(duplicate)
            .unwrap()
            .account
            .resolved_home()
            .unwrap();
        let recipe = recipe_on(&app, duplicate);
        let _ = app.update(Message::AccountUi(Action::ArchiveDuplicate(
            duplicate.clone(),
        )));
        assert!(app.account_ui.registry.is_archived(accounts[1].0));
        assert!(app.account_ui.account(duplicate).is_some());
        assert_eq!(
            app.account_ui
                .of(Provider::Codex)
                .filter(|state| !state.account.is_system())
                .count(),
            1
        );
        assert!(home.is_dir());
        assert_eq!(
            app.chat_account(Provider::Codex, &recipe).as_ref(),
            Some(duplicate)
        );
        assert!(
            !app.automation_account_choices()
                .iter()
                .any(|choice| &choice.id == duplicate)
        );
        let retained = app.account_ui.account(&accounts[0].1).unwrap();
        assert_eq!(app.account_ui.login_conflict(retained), None);
        let _ = app.accounts_pane();
    }

    #[test]
    fn a_probe_answer_updates_the_account_and_a_failure_keeps_its_figures() {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.accounts[0].id.clone();
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
        snapshot.detail = None;
        snapshot.windows = vec![UsageWindow {
            key: "session".into(),
            kind: account::WindowKind::Session,
            label: "Session".into(),
            used: 0.4,
            resets_at: None,
            span_secs: None,
            binding: false,
        }];
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: None,
                snapshot: Box::new(snapshot.clone()),
            },
            false,
        ))));
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.usage().present);
        assert_eq!(state.usage().snapshot.as_ref(), Some(&snapshot));
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(
            ticket.answered(Outcome::Failed("timed out".into()), false),
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(state.usage().snapshot.as_ref(), Some(&snapshot));
        assert_eq!(state.usage().failure.as_deref(), Some("timed out"));
        assert_eq!(state.schedule().failures(), 1);
        // Another window's older answer, read back from the cache, changes
        // nothing - not the figures, and not who the account belongs to.
        let mut older = UsageSnapshot::state(UsageStatus::NeedsLogin, "signed out", NOW - 1);
        older.source = UsageSource::Cache;
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: Some(account::Identity {
                    email: Some("someone@example.com".into()),
                    organization: None,
                    plan: None,
                    disputed_by: None,
                }),
                snapshot: Box::new(older),
            },
            false,
        ))));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(state.usage().snapshot.as_ref(), Some(&snapshot));
        assert_eq!(state.usage().identity, None);
        assert!(!state.schedule().in_flight(NOW));
    }

    #[test]
    fn a_delayed_probe_cannot_rewind_live_exhaustion_or_readmit_an_alternate() {
        // A delay longer than clock slack still cannot rewind a reading
        // stamped in the present; only a future current stamp signals rollback.
        for (source, delay) in [
            (UsageSource::Probe, 1_000),
            (UsageSource::Probe, schedule::CLOCK_SLACK + 1_000),
            (UsageSource::Cache, 1_000),
        ] {
            let mut app = context_inspector_test_app(false);
            let id = app.account_ui.add_managed_fixture(Provider::Claude, 1938);
            let recipe = recipe_on(&app, &id);
            let t2 = now_ms();
            let t1 = t2 - delay;
            let current = Account::system(Provider::Claude);
            app.account_ui
                .account_mut(&current.id())
                .unwrap()
                .usage_for_test()
                .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", t2));
            let key = app
                .account_ui
                .account(&id)
                .unwrap()
                .account
                .registry_key()
                .unwrap();
            let mut identity = app.account_ui.registry.find(key).unwrap().identity();
            identity.plan = Some("current plan".into());
            let previous = account::claude::parse_usage(
                &serde_json::json!({
                    "subscription_type": "current quota plan",
                    "rate_limits": {"limits": [{"kind": "session", "percent": 20.0}]},
                }),
                t1 - 1_000,
            );
            let (owner, ticket) = {
                let state = app.account_ui.account_mut(&id).unwrap();
                state.usage_for_test().identity = Some(identity.clone());
                state.usage_for_test().snapshot = Some(previous.clone());
                state.schedule_for_test().succeed(previous.observed_at);
                let ticket = state.start_probe(Trigger::Focus, t1);
                (state.owner, ticket)
            };
            assert_eq!(app.automatic_account(&current).unwrap().id(), id);
            let mut delayed = previous;
            delayed.source = source;
            delayed.observed_at = t1;
            let mut old_identity = identity.clone();
            old_identity.plan = Some("older plan".into());
            let held = Message::AccountUi(Action::ProbeFinished(ticket.answered(
                Outcome::Answered {
                    catalog: None,
                    identity: Some(old_identity),
                    snapshot: Box::new(delayed),
                },
                false,
            )));
            let rejection = LiveReport::Claude(
                account::claude::parse_rate_limit_event(&serde_json::json!({
                    "status": "rejected",
                    "unifiedWindows": {"five_hour": {"utilization": 1.0}},
                }))
                .unwrap(),
            );
            // The real reducers run; returned tasks stay unpolled, so no
            // provider, daemon or durable account operation is executed.
            drop(app.account_reported(Provider::Claude, &recipe, vec![(rejection, t2)]));
            let state = app.account_ui.account(&id).unwrap();
            let live = state.usage().snapshot.clone().unwrap();
            assert_eq!(live.status, UsageStatus::Limited);
            assert_eq!(live.source, UsageSource::Live);
            assert_eq!(live.observed_at, t2);
            assert_eq!(state.owner, owner);
            assert!(state.schedule().in_flight(t2));
            assert!(app.automatic_account(&current).is_none());

            drop(app.update(held));

            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(state.usage().snapshot.as_ref(), Some(&live), "{source:?}");
            assert_eq!(
                state.usage().identity.as_ref(),
                Some(&identity),
                "{source:?}"
            );
            assert!(state.usage().present);
            assert!(state.usage().failure.is_none());
            assert!(!state.schedule().in_flight(t2));
            assert!(!state.schedule().should_probe(
                Trigger::Tick,
                t2 + schedule::REFRESH_INTERVAL - 1,
                true,
            ));
            assert!(state.schedule().should_probe(
                Trigger::Tick,
                t2 + schedule::REFRESH_INTERVAL,
                true,
            ));
            assert!(app.automatic_account(&current).is_none(), "{source:?}");
        }
    }

    #[test]
    fn delayed_inventory_cannot_hold_a_reset_released_by_newer_live_usage() {
        use serde_json::json;
        let cache_dir = tempfile::tempdir().unwrap();
        let scoped = json!({
            "rateLimitType":"seven_day_overage_included",
            "utilization":0.98
        });
        let reports = [
            (
                json!({
                    "status":"allowed",
                    "unifiedWindows":{
                        "seven_day":{"utilization":0.5},
                        "seven_day_overage_included":{"utilization":0.98}
                    }
                }),
                0,
                false,
            ),
            (scoped.clone(), 1_000, false),
            (scoped, 1_000, true),
        ];

        for (report, account_age, inventory_usable) in reports {
            let mut app = context_inspector_test_app(false);
            app.account_ui.cache = Some(Cache::at(cache_dir.path()));
            let id = app.account_ui.add_managed_fixture(Provider::Claude, 1990);
            let recipe = recipe_on(&app, &id);
            let now = now_ms();
            let mut delayed = account::claude::parse_usage(
                &json!({"rate_limits":{
                "limits":[
                    {"kind":"weekly_all","percent":50},
                    {"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable 5.1"}},"percent":0}
                ],
                "cedar_ember":{"eligible":true,"grants":[
                    {"id":"fable","resets_left":2,"clears":["seven_day_overage_included"],
                     "usable_now":true,"use_requires_limit":false,
                     "percent_used":{"seven_day_overage_included":0}}
                ]}}}),
                now - 2_000,
            );
            assert!(!delayed.resets[0].is_available(unix_seconds(now)));
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().snapshot = Some(delayed.clone());
            state.probe.set_inventory_time_for_test(delayed.observed_at);
            let ticket = state.start_probe(Trigger::Manual, now - 1_000);
            let identity = state.usage().identity.clone();
            delayed.observed_at = now - 1_000;
            if inventory_usable {
                delayed.resets[0].usable = true;
                delayed.resets[0].unused_limit_hold = None;
            }
            let live =
                LiveReport::Claude(account::claude::parse_rate_limit_event(&report).unwrap());
            drop(app.account_reported(Provider::Claude, &recipe, vec![(live, now)]));
            let current = app
                .account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .as_ref()
                .unwrap();
            assert!(current.resets[0].is_available(unix_seconds(now)));
            assert!(app.account_ui.live_unsaved.remove(&id));

            drop(app.account_probed(ticket.answered(
                Outcome::Answered {
                    identity,
                    catalog: None,
                    snapshot: Box::new(delayed),
                },
                false,
            )));
            let state = app.account_ui.account(&id).unwrap();
            assert!(app.account_ui.live_unsaved.contains(&id));
            assert_eq!(state.probe.inventory_observed_at(), Some(now - 1_000));
            let current = state.usage().snapshot.as_ref().unwrap();
            assert_eq!(current.observed_at, now - account_age);
            let fable = current
                .windows
                .iter()
                .find(|window| window.key == "weekly_scoped:Fable 5.1")
                .unwrap();
            assert_eq!(fable.used, 0.98);
            assert!(current.resets[0].is_available(unix_seconds(now)));
            if account_age != 0 {
                assert_eq!(current.status, UsageStatus::Warning);
            }
        }
    }

    fn assert_restored_inventory_admits_full_probe(inventory_observed_at: Option<Millis>) {
        for provider in [Provider::Claude, Provider::Codex] {
            let mut app = context_inspector_test_app(false);
            app.account_ui.set_registry(Registry::default());
            app.refresh_ui.focused = true;
            let id = Account::system(provider).id();
            let now = now_ms();
            app.account_ui.restore(vec![Restored {
                id: id.clone(),
                present: true,
                entry: Some(Entry {
                    identity: Some(Identity {
                        email: Some("account@example.invalid".into()),
                        ..Identity::default()
                    }),
                    snapshot: UsageSnapshot::state(UsageStatus::Ok, "", now - 1_000),
                    inventory_observed_at,
                }),
            }]);
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state.probe.inventory_observed_at(),
                Some(inventory_observed_at.unwrap_or(0))
            );
            assert!(!state.schedule().should_probe(Trigger::Focus, now, true));
            let probe = app.probe_account(&id, Trigger::Focus, now);
            assert!(probe.is_some(), "{provider:?}");
            assert!(app.account_ui.pending_probe_is_forced_for_test(&id));
            drop(probe);
        }
    }

    #[test]
    fn a_live_figure_cached_before_close_does_not_make_inventory_look_fresh() {
        assert_restored_inventory_admits_full_probe(Some(
            now_ms() - 2 * schedule::REFRESH_INTERVAL,
        ));
    }

    #[test]
    fn restore_without_an_inventory_stamp_probes_in_full_on_first_focus() {
        assert_restored_inventory_admits_full_probe(None);
    }

    #[test]
    fn a_refocused_window_adopts_shared_usage_without_starting_another_probe() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.set_registry(Registry::default());
        app.refresh_ui.focused = false;
        let now = now_ms();
        let id = Account::system(Provider::Codex).id();
        let older = now - 2 * schedule::DISPLAY_STALE_AFTER;
        let cached_at = now - schedule::STALE_AFTER - 1_000;
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot =
            Some(UsageSnapshot::state(UsageStatus::Limited, "", older));
        state.probe.set_inventory_time_for_test(older);
        state.schedule_for_test().observe(older);
        assert!(state.schedule().should_probe(Trigger::Tick, now, true));
        assert!(app.accounts_surface_visible());

        app.refresh_ui.focused = true;
        drop(app.accounts_focus_changed(true, true));
        drop(app.update_account_ui(Action::Tick));
        assert!(app.account_ui.pending_probe_for_test(&id).is_none());

        drop(app.update_account_ui(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners: app.account_ui.discovery_owners(),
            restored: vec![Restored {
                id: id.clone(),
                present: true,
                entry: Some(Entry {
                    identity: Some(Identity {
                        email: Some("account@example.invalid".into()),
                        ..Identity::default()
                    }),
                    snapshot: UsageSnapshot::state(UsageStatus::Ok, "", cached_at),
                    inventory_observed_at: Some(cached_at),
                }),
            }],
            installed: BTreeMap::from([(Provider::Codex, true)]),
        }));
        let state = app.account_ui.account(&id).unwrap();
        let reading = state.probe.snapshot().unwrap();
        assert_eq!(reading.observed_at, cached_at);
        assert_eq!(reading.status, UsageStatus::Ok);
        assert_eq!(reading.source, UsageSource::Cache);
        assert_eq!(state.probe.inventory_observed_at(), Some(cached_at));
        assert!(app.account_ui.pending_probe_for_test(&id).is_none());
        assert!(!app.account_ui.focus_discovery_pending);
    }

    #[test]
    fn refocus_adopts_a_newer_login_or_sign_out_while_a_forced_probe_is_pending() {
        for provider in [Provider::Claude, Provider::Codex] {
            for signed_out in [false, true] {
                let mut app = context_inspector_test_app(false);
                app.account_ui.set_registry(Registry::default());
                let account = Account::system(provider);
                let id = account.id();
                let now = now_ms();
                let identity = |name| Identity {
                    email: Some(format!("{name}@example.invalid")),
                    ..Identity::default()
                };
                let quota = |observed_at, status, used| {
                    let mut snapshot = UsageSnapshot::state(status, "", observed_at);
                    snapshot.windows.push(UsageWindow {
                        key: "session".into(),
                        label: "Session".into(),
                        kind: account::WindowKind::Session,
                        used,
                        resets_at: None,
                        span_secs: None,
                        binding: false,
                    });
                    snapshot
                };
                let refocus = |app: &mut Cagents, identity, snapshot: UsageSnapshot| {
                    app.refresh_ui.focused = true;
                    drop(app.accounts_focus_changed(true, true));
                    drop(app.update_account_ui(Action::Located {
                        generation: app.account_ui.discovery_generation,
                        owners: app.account_ui.discovery_owners(),
                        restored: vec![Restored {
                            id: id.clone(),
                            present: true,
                            entry: Some(Entry {
                                identity,
                                inventory_observed_at: Some(snapshot.observed_at),
                                snapshot,
                            }),
                        }],
                        installed: BTreeMap::from([(provider, true)]),
                    }));
                    app.refresh_ui.focused = false;
                };

                let login_a = identity("a");
                let original = quota(now - 6 * 60_000, UsageStatus::Ok, 0.5);
                refocus(&mut app, Some(login_a.clone()), original.clone());
                assert!(app.routing_account_available(&account));
                assert!(app.account_ui.pending_probe_for_test(&id).is_none());

                refocus(&mut app, None, quota(now - 10, UsageStatus::Ok, 0.2));
                let state = app.account_ui.account(&id).unwrap();
                assert_eq!(
                    state.probe.snapshot().unwrap().observed_at,
                    original.observed_at
                );
                assert_eq!(state.probe.identity(), Some(&login_a));
                assert!(state.probe.inventory_invalidated_for_test());
                assert!(!app.routing_account_available(&account));
                let forced = state.probe.pending_for_test().unwrap().clone();
                assert!(forced.force());

                let (expected_login, expected) = if signed_out {
                    (None, UsageSnapshot::state(UsageStatus::NeedsLogin, "", now))
                } else {
                    (Some(identity("b")), quota(now, UsageStatus::Limited, 1.0))
                };
                // The provider can report sign-out while still naming the old login.
                let reported_login = expected_login.clone().or_else(|| Some(login_a.clone()));
                refocus(&mut app, reported_login, expected.clone());
                let assert_adopted = |app: &Cagents| {
                    let state = app.account_ui.account(&id).unwrap();
                    let snapshot = state.probe.snapshot().unwrap();
                    assert_eq!(state.probe.identity(), expected_login.as_ref());
                    assert_eq!(snapshot.status, expected.status);
                    assert_eq!(snapshot.observed_at, expected.observed_at);
                    assert_eq!(snapshot.windows, expected.windows);
                    assert_eq!(state.probe.inventory_observed_at(), Some(now));
                    assert!(!state.probe.inventory_invalidated_for_test());
                    assert_eq!(state.probe.has_fresh_cached_usage(now), !signed_out);
                    assert!(!app.routing_account_available(&account));
                };
                assert_adopted(&app);

                drop(app.account_probed(forced.answered(
                    Outcome::Answered {
                        identity: Some(login_a),
                        snapshot: Box::new(quota(now + 1, UsageStatus::Ok, 0.5)),
                        catalog: None,
                    },
                    false,
                )));
                assert_adopted(&app);
            }
        }
    }

    #[test]
    fn a_fresh_restored_inventory_waits_for_its_schedule() {
        for provider in [Provider::Claude, Provider::Codex] {
            let mut app = context_inspector_test_app(false);
            app.account_ui.set_registry(Registry::default());
            app.refresh_ui.focused = true;
            let id = Account::system(provider).id();
            let now = now_ms();
            app.account_ui.restore(vec![Restored {
                id: id.clone(),
                present: true,
                entry: Some(Entry {
                    identity: Some(Identity {
                        email: Some("account@example.invalid".into()),
                        ..Identity::default()
                    }),
                    snapshot: UsageSnapshot::state(UsageStatus::Ok, "", now - 1_000),
                    inventory_observed_at: Some(now - 2_000),
                }),
            }]);
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(state.probe.inventory_observed_at(), Some(now - 2_000));
            assert!(
                app.probe_account(&id, Trigger::Focus, now).is_none(),
                "{provider:?}"
            );
        }
    }

    #[test]
    fn probes_after_live_usage_accept_newer_readings_and_clock_rollback() {
        for clock_rolled_back in [false, true] {
            let mut app = context_inspector_test_app(false);
            let id = app.account_ui.add_managed_fixture(Provider::Claude, 1939);
            let recipe = recipe_on(&app, &id);
            let now = now_ms();
            let live_at = if clock_rolled_back {
                now + 10 * schedule::CLOCK_SLACK
            } else {
                now - 1_000
            };
            {
                let state = app.account_ui.account_mut(&id).unwrap();
                state.usage_for_test().snapshot =
                    Some(UsageSnapshot::state(UsageStatus::Ok, "", live_at - 1));
                state.schedule_for_test().succeed(live_at - 1);
                state.start_probe(Trigger::Focus, now);
            }
            let rejection = LiveReport::Claude(
                account::claude::parse_rate_limit_event(&serde_json::json!({"status": "rejected"}))
                    .unwrap(),
            );
            drop(app.account_reported(Provider::Claude, &recipe, vec![(rejection, live_at)]));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().source,
                UsageSource::Live
            );
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().observed_at,
                live_at
            );
            let ticket = state.probe.pending_for_test().unwrap();
            let key = state.account.registry_key().unwrap();
            let mut identity = app.account_ui.registry.find(key).unwrap().identity();
            identity.plan = Some("fresh probe plan".into());
            let current = Account::system(Provider::Claude);
            app.account_ui
                .account_mut(&current.id())
                .unwrap()
                .usage_for_test()
                .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", now));
            app.account_ui
                .account_mut(&id)
                .unwrap()
                .usage_for_test()
                .failure = Some("previous failure".into());
            let fresh = account::claude::parse_usage(
                &serde_json::json!({
                    "rate_limits": {"limits": [{"kind": "session", "percent": 30.0}]},
                }),
                now,
            );

            drop(
                app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                    Outcome::Answered {
                        catalog: None,
                        identity: Some(identity.clone()),
                        snapshot: Box::new(fresh.clone()),
                    },
                    false,
                )))),
            );

            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state.usage().snapshot.as_ref(),
                Some(&fresh),
                "{clock_rolled_back}"
            );
            assert_eq!(state.usage().identity.as_ref(), Some(&identity));
            assert!(state.usage().present);
            assert!(state.usage().failure.is_none());
            assert!(!state.schedule().in_flight(now));
            assert_eq!(state.schedule().failures(), 0);
            assert!(!state.schedule().should_probe(
                Trigger::Tick,
                now + schedule::REFRESH_INTERVAL - 1,
                true,
            ));
            assert!(state.schedule().should_probe(
                Trigger::Tick,
                now + schedule::REFRESH_INTERVAL,
                true,
            ));
            assert_eq!(app.automatic_account(&current).unwrap().id(), id);
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum CollectedProbeCase {
        Delayed,
        DelayedPastSlackWithNewerCatalog,
        Newer,
        ClockRollback,
        SignedOut,
        MissingCatalog,
    }

    fn assert_collected_probe_pending<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(future.poll(&mut context).is_pending());
    }

    async fn collected_quota_interleaving(provider: Provider, case: CollectedProbeCase) {
        use probe::collector_fixture::{Frames, held_outcome};
        use std::{cell::RefCell, collections::VecDeque};
        use tokio::sync::oneshot;

        let mut app = context_inspector_test_app(false);
        assert!(app.account_ui.cache.is_none());
        assert!(app.account_ui.store.is_none());
        let id = app.account_ui.add_managed_fixture(provider, 2017);
        let recipe = recipe_on(&app, &id);
        let account = app.account_ui.account(&id).unwrap().account.clone();
        let current = Account::system(provider);
        let now = now_ms();
        let delay = if matches!(case, CollectedProbeCase::DelayedPastSlackWithNewerCatalog) {
            schedule::CLOCK_SLACK + 1_000
        } else {
            1_000
        };
        let quota_at = if matches!(
            case,
            CollectedProbeCase::Newer | CollectedProbeCase::ClockRollback
        ) {
            now
        } else {
            now - delay
        };
        let live_at = match case {
            CollectedProbeCase::Newer => now - 1_000,
            CollectedProbeCase::ClockRollback => now + 10 * schedule::CLOCK_SLACK,
            _ => now,
        };
        let auth_at = now + 1_000;
        let models_at = auth_at + 1;
        let signed_out = matches!(case, CollectedProbeCase::SignedOut);
        let missing_catalog = matches!(case, CollectedProbeCase::MissingCatalog);
        let keep_live = matches!(
            case,
            CollectedProbeCase::Delayed
                | CollectedProbeCase::DelayedPastSlackWithNewerCatalog
                | CollectedProbeCase::MissingCatalog
        );
        app.account_ui
            .account_mut(&current.id())
            .unwrap()
            .usage_for_test()
            .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", now));
        let key = account.registry_key().unwrap();
        let mut identity = app.account_ui.registry.find(key).unwrap().identity();
        identity.plan = Some("retained plan".into());
        let email = identity.email.clone().unwrap();
        let quota = match provider {
            Provider::Claude => serde_json::json!({
                "subscription_type":"collected plan",
                "rate_limits":{"limits":[{"kind":"session","percent":20.0}]},
            }),
            Provider::Codex => serde_json::json!({
                "ordinaryUsageAllowed":true,
                "rateLimits":{"limitId":"codex","primary":{
                    "usedPercent":20.0,"windowDurationMins":300}},
            }),
            _ => unreachable!("this fixture exercises the two real collectors"),
        };
        let previous = match provider {
            Provider::Claude => account::claude::parse_usage(&quota, quota_at - 1_000),
            Provider::Codex => account::codex::parse_rate_limits(&quota, quota_at - 1_000),
            _ => unreachable!(),
        };
        let (owner, ticket) = {
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().identity = Some(identity.clone());
            state.usage_for_test().snapshot = Some(previous.clone());
            state.schedule_for_test().succeed(previous.observed_at);
            let ticket = state.start_probe(Trigger::Focus, quota_at);
            (state.owner, ticket)
        };
        assert_eq!(
            app.automatic_account(&current).unwrap().id(),
            id,
            "{case:?}"
        );
        let catalog = |observed_at, name: &str| Catalog {
            observed_at,
            models: vec![crate::chat::Model {
                id: name.into(),
                label: name.into(),
                reasoning: Vec::new(),
            }],
            default_model: None,
            reasoning_defaults: Default::default(),
        };
        let known_catalog = catalog(
            if matches!(case, CollectedProbeCase::DelayedPastSlackWithNewerCatalog) {
                models_at + 10
            } else {
                quota_at - 2
            },
            "fixture-known-model",
        );
        assert!(
            app.account_ui
                .take_catalog(provider, known_catalog.clone(), now)
        );
        let other_provider = if provider == Provider::Claude {
            Provider::Codex
        } else {
            Provider::Claude
        };
        let other_catalog = catalog(now, "fixture-unrelated-model");
        assert!(
            app.account_ui
                .take_catalog(other_provider, other_catalog.clone(), now)
        );
        let (frames, observations) = match provider {
            Provider::Claude => (
                Frames::Claude {
                    initialize: serde_json::json!({"type":"control_response","response":{
                    "subtype":"success","request_id":"cagents-usage-initialize",
                    "response":{"models":if missing_catalog { serde_json::json!([]) } else {
                        serde_json::json!([{"value":"opus"}])
                    }}}}),
                    quota: serde_json::json!({"type":"control_response","response":{
                        "subtype":"success","request_id":"cagents-usage","response":quota}}),
                    auth: serde_json::json!({"loggedIn":!signed_out,"email":email,
                        "subscriptionType":"collected auth plan"}),
                },
                vec![quota_at - 1, quota_at, auth_at],
            ),
            Provider::Codex => (
                Frames::Codex {
                    quota: serde_json::json!({"id":3,"result":quota}),
                    account: if signed_out {
                        serde_json::json!({"id":2,"result":{"account":null,"requiresOpenaiAuth":true}})
                    } else {
                        serde_json::json!({"id":2,"result":{"account":{
                            "type":"chatgpt","email":email,"planType":"collected auth plan"},
                            "requiresOpenaiAuth":true}})
                    },
                    models: (!missing_catalog).then(|| {
                        serde_json::json!({"id":4,"result":{
                        "data":[{"model":"gpt-5"}]}})
                    }),
                },
                if missing_catalog {
                    vec![quota_at, auth_at]
                } else {
                    vec![quota_at, auth_at, models_at]
                },
            ),
            _ => unreachable!(),
        };
        // Only actual matched collector observations consume this local clock.
        // No system/provider clock changes and no completion-time stamping.
        let clock = RefCell::new(VecDeque::from(observations));
        let (quota_seen, mut quota_observed) = oneshot::channel();
        let (nonquota_ready, nonquota_wait) = oneshot::channel();
        let (close_ready, close_wait) = oneshot::channel();
        let mut completion = Box::pin(held_outcome(
            account.clone(),
            frames,
            || {
                clock
                    .borrow_mut()
                    .pop_front()
                    .expect("unexpected collector clock read")
            },
            quota_seen,
            nonquota_wait,
            close_wait,
        ));
        assert_collected_probe_pending(completion.as_mut());
        assert!(quota_observed.try_recv().is_ok());
        assert_eq!(
            clock.borrow().len(),
            if provider == Provider::Codex && !missing_catalog {
                2
            } else {
                1
            }
        );
        let rejection = match provider {
            Provider::Claude => LiveReport::Claude(
                account::claude::parse_rate_limit_event(
                    &serde_json::json!({"status":"rejected","unifiedWindows":{
                    "five_hour":{"utilization":1.0}}}),
                )
                .unwrap(),
            ),
            Provider::Codex => LiveReport::CodexLimits(
                account::codex::parse_update(&serde_json::json!({"rateLimits":{"limitId":"codex",
                    "rateLimitReachedType":"fixture-exhausted",
                    "primary":{"usedPercent":100.0,"windowDurationMins":300}}}))
                .unwrap(),
            ),
            _ => unreachable!(),
        };
        drop(app.account_reported(provider, &recipe, vec![(rejection, live_at)]));
        let state = app.account_ui.account(&id).unwrap();
        let live = state.usage().snapshot.clone().unwrap();
        assert_eq!(live.status, UsageStatus::Limited, "{case:?}");
        assert_eq!(live.source, UsageSource::Live);
        assert_eq!(live.observed_at, live_at);
        assert_eq!(state.owner, owner);
        assert!(state.schedule().in_flight(now));
        assert!(app.automatic_account(&current).is_none());

        nonquota_ready.send(()).unwrap();
        assert_collected_probe_pending(completion.as_mut());
        assert!(clock.borrow().is_empty());
        assert_eq!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .as_ref(),
            Some(&live)
        );
        close_ready.send(()).unwrap();
        let outcome = completion.await.unwrap();
        let (produced_identity, produced_snapshot, produced_catalog) = match &outcome {
            Outcome::Answered {
                identity,
                snapshot,
                catalog,
            } => (
                identity.clone(),
                UsageSnapshot::clone(snapshot),
                catalog.clone(),
            ),
            _ => panic!("actual collector/finisher must build the answer"),
        };
        assert_eq!(produced_snapshot.source, UsageSource::Probe);
        assert_eq!(
            produced_snapshot.observed_at,
            if signed_out { auth_at } else { quota_at }
        );
        assert_eq!(
            produced_snapshot.status,
            if signed_out {
                UsageStatus::NeedsLogin
            } else {
                UsageStatus::Ok
            }
        );
        assert!(clock.borrow().is_empty());
        if signed_out {
            assert!(produced_identity.is_none());
        } else {
            assert_eq!(produced_identity.as_ref().unwrap().email, identity.email);
            assert!(!produced_snapshot.windows.is_empty());
        }
        if missing_catalog {
            assert!(produced_catalog.is_none());
        } else {
            let listed = produced_catalog.as_ref().unwrap();
            assert_eq!(
                listed.observed_at,
                if provider == Provider::Claude {
                    quota_at - 1
                } else {
                    models_at
                }
            );
            assert_eq!(
                listed.models[0].id,
                if provider == Provider::Claude {
                    "opus"
                } else {
                    "gpt-5"
                }
            );
        }
        // The Outcome is untouched: only the actual production finisher built
        // it. Returned UI/provider/cache Tasks remain unpolled.
        drop(app.update(Message::AccountUi(Action::ProbeFinished(
            ticket.answered(outcome, false),
        ))));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(state.owner, owner);
        assert_eq!(state.account, account);
        assert!(state.usage().present);
        assert!(state.usage().failure.is_none());
        assert!(!state.schedule().in_flight(now));
        assert_eq!(state.schedule().failures(), 0);
        if keep_live {
            assert_eq!(state.usage().snapshot.as_ref(), Some(&live), "{case:?}");
            assert_eq!(state.usage().identity.as_ref(), Some(&identity));
            assert!(app.automatic_account(&current).is_none());
        } else {
            assert_eq!(
                state.usage().snapshot.as_ref(),
                Some(&produced_snapshot),
                "{case:?}"
            );
            assert_eq!(
                state.usage().identity.as_ref(),
                produced_identity.as_ref().or(Some(&identity))
            );
            if signed_out {
                assert!(app.automatic_account(&current).is_none());
            } else {
                assert_eq!(
                    app.automatic_account(&current).unwrap().id(),
                    id,
                    "{case:?}"
                );
            }
        }
        let observed_at = if keep_live {
            live_at
        } else {
            produced_snapshot.observed_at
        };
        assert!(!state.schedule().should_probe(
            Trigger::Tick,
            observed_at + schedule::REFRESH_INTERVAL - 1,
            true
        ));
        assert!(state.schedule().should_probe(
            Trigger::Tick,
            observed_at + schedule::REFRESH_INTERVAL,
            true
        ));
        let expected_catalog = if missing_catalog
            || matches!(case, CollectedProbeCase::DelayedPastSlackWithNewerCatalog)
        {
            known_catalog
        } else {
            produced_catalog
                .expect("this case must publish its independently observed list")
                .catalog
        };
        assert_eq!(app.account_ui.catalog(provider), Some(&expected_catalog));
        assert_eq!(app.account_ui.catalog(other_provider), Some(&other_catalog));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn claude_collected_quota_does_not_rewind_newer_live_rejection() {
        for case in [
            CollectedProbeCase::Delayed,
            CollectedProbeCase::DelayedPastSlackWithNewerCatalog,
            CollectedProbeCase::Newer,
            CollectedProbeCase::ClockRollback,
            CollectedProbeCase::SignedOut,
            CollectedProbeCase::MissingCatalog,
        ] {
            collected_quota_interleaving(Provider::Claude, case).await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn codex_collected_quota_does_not_rewind_newer_live_rejection() {
        for case in [
            CollectedProbeCase::Delayed,
            CollectedProbeCase::DelayedPastSlackWithNewerCatalog,
            CollectedProbeCase::Newer,
            CollectedProbeCase::ClockRollback,
            CollectedProbeCase::SignedOut,
            CollectedProbeCase::MissingCatalog,
        ] {
            collected_quota_interleaving(Provider::Codex, case).await;
        }
    }

    async fn collected_ticket_answer(
        app: &Cagents,
        id: &AccountId,
        quota_at: Millis,
        catalog_at: Millis,
    ) -> Outcome {
        use probe::collector_fixture::{Frames, held_outcome};
        use std::{cell::RefCell, collections::VecDeque};
        use tokio::sync::oneshot;

        let account = app.account_ui.account(id).unwrap().account.clone();
        let email = app
            .account_ui
            .registry
            .find(account.registry_key().unwrap())
            .unwrap()
            .identity()
            .email
            .unwrap();
        let (frames, observations) = match account.provider {
            Provider::Claude => (
                Frames::Claude {
                    initialize: serde_json::json!({"type":"control_response","response":{
                    "subtype":"success","request_id":"cagents-usage-initialize",
                    "response":{"models":[{"value":"opus"}]}}}),
                    quota: serde_json::json!({"type":"control_response","response":{
                    "subtype":"success","request_id":"cagents-usage","response":{
                        "rate_limits":{"limits":[{"kind":"session","percent":20.0}]}}}}),
                    auth: serde_json::json!({"loggedIn":true,"email":email.clone()}),
                },
                vec![catalog_at, quota_at, quota_at + 1],
            ),
            Provider::Codex => (
                Frames::Codex {
                    quota: serde_json::json!({"id":3,"result":{"ordinaryUsageAllowed":true,
                    "rateLimits":{"limitId":"codex","primary":{
                        "usedPercent":20.0,"windowDurationMins":300}}}}),
                    account: serde_json::json!({"id":2,"result":{"account":{
                    "type":"chatgpt","email":email.clone()},"requiresOpenaiAuth":true}}),
                    models: Some(serde_json::json!({"id":4,"result":{
                    "data":[{"model":"gpt-5"}]}})),
                },
                vec![quota_at, quota_at + 1, catalog_at],
            ),
            _ => unreachable!("the two scheduled CLI collectors"),
        };
        let clock = RefCell::new(VecDeque::from(observations));
        let (seen, mut observed) = oneshot::channel();
        let (ready, wait) = oneshot::channel();
        let (closed, close) = oneshot::channel();
        ready.send(()).unwrap();
        closed.send(()).unwrap();
        let outcome = held_outcome(
            account,
            frames,
            || {
                clock
                    .borrow_mut()
                    .pop_front()
                    .expect("only matched observations read this clock")
            },
            seen,
            wait,
            close,
        )
        .await
        .unwrap();
        assert!(observed.try_recv().is_ok());
        assert!(clock.borrow().is_empty());
        let Outcome::Answered {
            identity,
            snapshot,
            catalog,
        } = &outcome
        else {
            panic!("the real collector and finisher must build the answer");
        };
        assert_eq!(
            identity.as_ref().unwrap().email.as_deref(),
            Some(email.as_str())
        );
        assert_eq!(snapshot.source, UsageSource::Probe);
        assert_eq!(snapshot.status, UsageStatus::Ok);
        assert_eq!(snapshot.observed_at, quota_at);
        assert!(!snapshot.windows.is_empty());
        assert_eq!(catalog.as_ref().unwrap().observed_at, catalog_at);
        outcome
    }

    async fn seed_ticket_account(app: &mut Cagents, id: &AccountId, now: Millis) {
        let Outcome::Answered {
            identity,
            snapshot,
            catalog,
        } = collected_ticket_answer(app, id, now, now - 1).await
        else {
            unreachable!()
        };
        let state = app.account_ui.account_mut(id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().identity = identity;
        state.schedule_for_test().succeed(snapshot.observed_at);
        state.usage_for_test().snapshot = Some(*snapshot);
        let provider = state.account.provider;
        app.account_ui.take_catalog(provider, catalog.unwrap(), now);
    }

    fn admit_actual_ticket(app: &mut Cagents, id: &AccountId, now: Millis) -> (u64, Request) {
        // This runs the actual gates and scheduling admission, but never polls
        // a provider, remote request, cache or process task.
        drop(
            app.probe_account(id, Trigger::Manual, now)
                .expect("actual probe admission"),
        );
        (
            app.account_ui.probe_owner(id).unwrap(),
            app.account_ui.pending_probe_for_test(id).unwrap(),
        )
    }

    type ProbeRowEffects = (
        AccountId,
        u64,
        Account,
        bool,
        Option<Identity>,
        Option<UsageSnapshot>,
        Schedule,
        Option<String>,
        Option<Trigger>,
        (Option<Identity>, Option<TerminalId>),
    );
    type ProbeReplyEffects = (
        Millis,
        Registry,
        BTreeMap<Provider, CatalogObservation>,
        Option<AccountId>,
        Vec<ProbeRowEffects>,
        (
            BTreeMap<AccountId, Identity>,
            BTreeSet<AccountId>,
            BTreeSet<AccountId>,
            BTreeSet<Provider>,
            bool,
        ),
    );

    fn probe_reply_effects(app: &Cagents) -> ProbeReplyEffects {
        let ui = &app.account_ui;
        (
            ui.now_ms,
            ui.registry.clone(),
            ui.catalogs.clone(),
            ui.popover.clone(),
            ui.accounts
                .iter()
                .map(|state| {
                    (
                        state.id.clone(),
                        state.owner,
                        state.account.clone(),
                        state.usage().present,
                        state.usage().identity.clone(),
                        state.usage().snapshot.clone(),
                        state.schedule().clone(),
                        state.usage().failure.clone(),
                        state.queued,
                        (
                            state.probe.signing_in_from_for_test().cloned(),
                            state.sign_in_terminal,
                        ),
                    )
                })
                .collect(),
            (
                ui.login_changes_reported.clone(),
                ui.login_changes_unconfirmed.clone(),
                ui.live_unsaved.clone(),
                ui.catalogs_unsaved.clone(),
                ui.saving_live,
            ),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn expired_probe_replies_cannot_consume_a_successor_slot() {
        for provider in [Provider::Claude, Provider::Codex] {
            for completion in ["answered", "failed", "busy"] {
                let mut app = context_inspector_test_app(false);
                app.refresh_ui.focused = true;
                assert!(app.account_ui.cache.is_none() && app.account_ui.store.is_none());
                let id = app.account_ui.add_managed_fixture(provider, 1938001);
                let queued = app.account_ui.add_managed_fixture(provider, 1938002);
                let recipe = recipe_on(&app, &id);
                let now = now_ms();
                let first = now - schedule::IN_FLIGHT_LIMIT - 1;
                seed_ticket_account(&mut app, &id, first - 1_000).await;
                let current = Account::system(provider);
                app.account_ui
                    .account_mut(&current.id())
                    .unwrap()
                    .usage_for_test()
                    .snapshot = Some(UsageSnapshot::state(UsageStatus::Limited, "", now));
                let (owner, a) = admit_actual_ticket(&mut app, &id, first);
                // Rejected in-flight/busy admissions cannot replace a ticket.
                assert!(app.probe_account(&id, Trigger::Manual, first + 1).is_none());
                assert!(app.account_ui.pending_probe_for_test(&id).unwrap().same(&a));
                assert!(
                    app.probe_account(&queued, Trigger::Manual, first + 1)
                        .is_none()
                );
                assert!(app.account_ui.pending_probe_for_test(&queued).is_none());
                let outcome = match completion {
                    "answered" => collected_ticket_answer(&app, &id, first + 1, now + 10).await,
                    "failed" => Outcome::Failed("original A failed".into()),
                    "busy" => Outcome::Busy,
                    _ => unreachable!(),
                };
                let old = Action::ProbeFinished(a.answered(outcome, false));
                let rejection = match provider {
                    Provider::Claude => LiveReport::Claude(
                        account::claude::parse_rate_limit_event(
                            &serde_json::json!({"status":"rejected","unifiedWindows":{
                            "five_hour":{"utilization":1.0}}}),
                        )
                        .unwrap(),
                    ),
                    Provider::Codex => LiveReport::CodexLimits(
                        account::codex::parse_update(
                            &serde_json::json!({"rateLimits":{"limitId":"codex",
                            "rateLimitReachedType":"fixture-exhausted","primary":{
                                "usedPercent":100.0,"windowDurationMins":300}}}),
                        )
                        .unwrap(),
                    ),
                    _ => unreachable!(),
                };
                drop(app.account_reported(provider, &recipe, vec![(rejection, now - 1)]));
                assert!(app.automatic_account(&current).is_none());
                let (same_owner, b) = admit_actual_ticket(&mut app, &id, now);
                assert_eq!(same_owner, owner);
                let state = app.account_ui.account_mut(&id).unwrap();
                // A stale completion must not even refresh this login watch.
                state.schedule_for_test().await_login(now);
                state.probe.set_signing_in_from_for_test();
                state.sign_in_terminal = Some(TerminalId::new());
                state.usage_for_test().failure =
                    Some("previous failure retained while B runs".into());
                app.account_ui.account_mut(&queued).unwrap().queued = Some(Trigger::Focus);
                let before = probe_reply_effects(&app);
                drop(app.update(Message::AccountUi(old.clone())));
                assert_eq!(
                    probe_reply_effects(&app),
                    before,
                    "{provider:?} {completion}"
                );
                assert!(app.account_ui.pending_probe_for_test(&id).unwrap().same(&b));
                assert!(app.account_ui.pending_probe_for_test(&queued).is_none());
                assert!(app.automatic_account(&current).is_none());

                let outcome = collected_ticket_answer(&app, &id, now, now + 20).await;
                let expected = outcome.clone();
                let current_reply = Action::ProbeFinished(b.answered(outcome, false));
                drop(app.update(Message::AccountUi(current_reply.clone())));
                let Outcome::Answered {
                    identity,
                    snapshot,
                    catalog,
                } = expected
                else {
                    unreachable!()
                };
                let state = app.account_ui.account(&id).unwrap();
                assert_eq!(state.usage().snapshot.as_ref(), Some(&*snapshot));
                assert_eq!(state.usage().identity, identity);
                assert!(state.usage().failure.is_none());
                assert!(!state.schedule().in_flight(now));
                assert!(app.account_ui.pending_probe_for_test(&id).is_none());
                assert_eq!(app.account_ui.catalog(provider), catalog.as_deref());
                assert_eq!(app.automatic_account(&current).unwrap().id(), id);
                let queued_ticket = app.account_ui.pending_probe_for_test(&queued).unwrap();
                let settled = probe_reply_effects(&app);
                for duplicate in [old, current_reply] {
                    drop(app.update(Message::AccountUi(duplicate)));
                    assert_eq!(probe_reply_effects(&app), settled);
                    assert!(
                        app.account_ui
                            .pending_probe_for_test(&queued)
                            .unwrap()
                            .same(&queued_ticket)
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn probe_completion_tickets_are_single_use_across_successor_and_owner_changes() {
        let mut app = context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let id = app.account_ui.add_managed_fixture(Provider::Codex, 1938003);
        let other = app
            .account_ui
            .add_managed_fixture(Provider::Claude, 1938004);
        let now = now_ms();
        let first = now - schedule::IN_FLIGHT_LIMIT - 1;
        seed_ticket_account(&mut app, &id, first - 1_000).await;
        seed_ticket_account(&mut app, &other, first - 1_000).await;
        let (owner, a) = admit_actual_ticket(&mut app, &id, first);
        let old = Action::ProbeFinished(a.answered(
            collected_ticket_answer(&app, &id, first + 1, first + 2).await,
            false,
        ));
        drop(app.update(Message::AccountUi(old.clone())));
        assert!(app.account_ui.pending_probe_for_test(&id).is_none());
        let settled = probe_reply_effects(&app);
        drop(app.update(Message::AccountUi(old.clone())));
        assert_eq!(probe_reply_effects(&app), settled);

        let (same_owner, b) = admit_actual_ticket(&mut app, &id, now);
        assert_eq!(same_owner, owner);
        let outcome = collected_ticket_answer(&app, &id, now, now + 1).await;
        let (_, c) = admit_actual_ticket(&mut app, &other, now);
        let current = probe_reply_effects(&app);
        drop(app.update(Message::AccountUi(old)));
        assert_eq!(probe_reply_effects(&app), current);
        assert!(app.account_ui.pending_probe_for_test(&id).unwrap().same(&b));
        assert!(
            app.account_ui
                .pending_probe_for_test(&other)
                .unwrap()
                .same(&c)
        );
        // Use the actual login lifecycle invalidation. A fresh admission on
        // the same home has a new owner and a new request identity.
        app.account_ui.account_mut(&id).unwrap().begin_sign_in(now);
        assert!(app.account_ui.pending_probe_for_test(&id).is_none());
        let (new_owner, d) = admit_actual_ticket(&mut app, &id, now);
        assert_ne!(new_owner, owner);
        let current = probe_reply_effects(&app);
        let rejected = Action::ProbeFinished(b.answered(outcome.clone(), false));
        drop(app.update(Message::AccountUi(rejected)));
        assert_eq!(probe_reply_effects(&app), current);
        assert!(app.account_ui.pending_probe_for_test(&id).unwrap().same(&d));
        let accepted = Action::ProbeFinished(d.answered(outcome, false));
        drop(app.update(Message::AccountUi(accepted.clone())));
        assert!(app.account_ui.pending_probe_for_test(&id).is_none());
        assert_eq!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .as_ref()
                .unwrap()
                .observed_at,
            now
        );
        let settled = probe_reply_effects(&app);
        drop(app.update(Message::AccountUi(accepted)));
        assert_eq!(probe_reply_effects(&app), settled);
        assert!(
            app.account_ui
                .pending_probe_for_test(&other)
                .unwrap()
                .same(&c)
        );
    }

    fn quota_retention_frames(
        provider: Provider,
        quota: serde_json::Value,
    ) -> probe::collector_fixture::Frames {
        use probe::collector_fixture::Frames;
        match provider {
            Provider::Claude => Frames::Claude {
                initialize: serde_json::json!({"type":"control_response","response":{
                    "subtype":"success","request_id":"cagents-usage-initialize",
                    "response":{"models":[{"value":"opus"}]}}}),
                quota: serde_json::json!({"type":"control_response","response":{
                    "subtype":"success","request_id":"cagents-usage","response":quota}}),
                auth: serde_json::json!({"loggedIn":true,"email":"system@fixture.invalid",
                    "subscriptionType":"max"}),
            },
            Provider::Codex => Frames::Codex {
                quota: serde_json::json!({"id":3,"result":quota}),
                account: serde_json::json!({"id":2,"result":{"account":{
                    "type":"chatgpt","email":"system@fixture.invalid","planType":"pro"},
                    "requiresOpenaiAuth":true}}),
                models: Some(serde_json::json!({"id":4,"result":{"data":[{"model":"gpt-5"}]}})),
            },
            _ => unreachable!("the two scheduled quota providers"),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sparse_quota_completions_retain_known_system_usage_and_recover_on_current_answer() {
        use probe::collector_fixture::held_completion;
        use std::{cell::RefCell, collections::VecDeque};
        use tokio::sync::oneshot;

        for provider in [Provider::Claude, Provider::Codex] {
            for case in ["known-unknown", "known-malformed", "empty-unknown"] {
                let known = case != "empty-unknown";
                let mut app = context_inspector_test_app(false);
                app.refresh_ui.focused = true;
                assert!(app.account_ui.cache.is_none() && app.account_ui.store.is_none());
                let exhausted = app.account_ui.add_managed_fixture(provider, 1938005);
                // This remains a SYSTEM row, with a literal synthetic host
                // path so routing checks never resolve the user's home.
                let system = Account {
                    provider,
                    home: account::AccountHome::SystemAt {
                        path: PathBuf::from(format!(
                            "/cagents-fixture/quota-retention/{}",
                            provider.executable()
                        )),
                    },
                };
                let id = system.id();
                assert!(system.is_system());
                *app.account_ui.account_mut(&id).unwrap() = AccountState::new(system.clone());
                app.account_ui.registry.set_default(&system);
                app.account_ui.installed.insert(provider, true);
                assert!(
                    !table::row_ids_for_test(&app.account_ui, provider).contains(&id),
                    "an unobserved system account without an error stays hidden"
                );
                let now = now_ms();
                let first = now - schedule::MANUAL_DEBOUNCE - 1;
                let prior = now - schedule::STALE_AFTER - 1_000;
                app.account_ui
                    .account_mut(&exhausted)
                    .unwrap()
                    .usage_for_test()
                    .snapshot = Some(match provider {
                    Provider::Claude => account::claude::parse_usage(
                        &serde_json::json!({
                            "rate_limits":{"limits":[{"kind":"session","percent":100.0}]},
                        }),
                        now,
                    ),
                    Provider::Codex => account::codex::parse_rate_limits(
                        &serde_json::json!({
                            "ordinaryUsageAllowed":false,"rateLimits":{"limitId":"codex",
                                "primary":{"usedPercent":100.0,"windowDurationMins":300}},
                        }),
                        now,
                    ),
                    _ => unreachable!(),
                });
                let current = app.account_ui.account(&exhausted).unwrap().account.clone();
                let valid = match provider {
                    Provider::Claude => serde_json::json!({"subscription_type":"max",
                        "rate_limits_available":true,"rate_limits":{
                            "limits":[{"kind":"session","percent":20.0}],
                            "spend":{"enabled":true,"percent":25.0,
                                "used":{"amount_minor":250,"exponent":2,"currency":"USD"},
                                "limit":{"amount_minor":1000,"exponent":2,"currency":"USD"}}}}),
                    Provider::Codex => serde_json::json!({"ordinaryUsageAllowed":true,
                        "rateLimits":{"limitId":"codex","planType":"pro",
                            "primary":{"usedPercent":20.0,"windowDurationMins":300},
                            "credits":{"hasCredits":true,"unlimited":false,"balance":"$12.34"}}}),
                    _ => unreachable!(),
                };
                let malformed = match provider {
                    Provider::Claude => serde_json::json!({"subscription_type":"unusable new plan",
                        "rate_limits":{"limits":[{"kind":"session","percent":"not a number"}],
                            "five_hour":{"utilization":"not a number"}}}),
                    Provider::Codex => serde_json::json!({"rateLimits":{"limitId":"codex",
                        "planType":"unusable new plan","primary":{"usedPercent":"not a number"}}}),
                    _ => unreachable!(),
                };
                // Seed and recovery also use actual collectors and the real
                // reducer. No Outcome::Failed/Answered is built in this test.
                for phase in [0, 1, 2].into_iter().filter(|phase| known || *phase != 0) {
                    let admitted_at = match phase {
                        0 => prior - schedule::MANUAL_DEBOUNCE - 1,
                        1 => first,
                        _ => now_ms(),
                    };
                    let observed_at = match phase {
                        0 => prior,
                        1 => now - 200,
                        _ => admitted_at,
                    };
                    let quota = if phase != 1 {
                        valid.clone()
                    } else if case == "known-malformed" {
                        malformed.clone()
                    } else {
                        serde_json::json!({})
                    };
                    let (owner, ticket) = if phase == 2 {
                        assert!(table::row_ids_for_test(&app.account_ui, provider).contains(&id));
                        assert!(app.account_ui.pending_probe_for_test(&id).is_none());
                        assert!(
                            app.account_ui
                                .account(&id)
                                .unwrap()
                                .schedule()
                                .manual_ready(admitted_at)
                        );
                        // The row's real Refresh action admits recovery; its
                        // provider Task stays unpolled, as in the other phases.
                        drop(app.update(Message::AccountUi(Action::Refresh(id.clone()))));
                        app.settle_discovery_for_test();
                        (
                            app.account_ui.probe_owner(&id).unwrap(),
                            app.account_ui
                                .pending_probe_for_test(&id)
                                .expect("the visible row's Refresh admitted recovery"),
                        )
                    } else {
                        admit_actual_ticket(&mut app, &id, admitted_at)
                    };
                    let state = app.account_ui.account(&id).unwrap();
                    let retained = (
                        state.usage().snapshot.clone(),
                        state.usage().identity.clone(),
                        state.usage().present,
                    );
                    let retained_catalog = app.account_ui.catalog(provider).cloned();
                    let waiting = probe_reply_effects(&app);
                    let clock = RefCell::new(VecDeque::from(match provider {
                        Provider::Claude => vec![observed_at - 1, observed_at, observed_at + 1],
                        Provider::Codex => vec![observed_at, observed_at + 1, observed_at + 2],
                        _ => unreachable!(),
                    }));
                    let (seen, mut observed) = oneshot::channel();
                    let (ready, wait) = oneshot::channel();
                    let (closed, close) = oneshot::channel();
                    let mut completion = Box::pin(held_completion(
                        system.clone(),
                        quota_retention_frames(provider, quota),
                        || {
                            clock
                                .borrow_mut()
                                .pop_front()
                                .expect("matched collector observation")
                        },
                        seen,
                        wait,
                        close,
                    ));
                    assert_collected_probe_pending(completion.as_mut());
                    assert!(observed.try_recv().is_ok());
                    assert_eq!(probe_reply_effects(&app), waiting);
                    ready.send(()).unwrap();
                    assert_collected_probe_pending(completion.as_mut());
                    assert!(clock.borrow().is_empty());
                    assert_eq!(probe_reply_effects(&app), waiting);
                    closed.send(()).unwrap();
                    let outcome = completion.await;
                    let produced = outcome.clone();
                    drop(app.update(Message::AccountUi(Action::ProbeFinished(
                        ticket.answered(outcome, false),
                    ))));
                    let finished = app.account_ui.now_ms;
                    let state = app.account_ui.account(&id).unwrap();
                    assert_eq!(state.account, system);
                    assert_eq!(state.owner, owner);
                    assert!(app.account_ui.pending_probe_for_test(&id).is_none());
                    assert!(!state.schedule().in_flight(finished));
                    assert!(
                        table::row_ids_for_test(&app.account_ui, provider).contains(&id),
                        "{provider:?} {case} phase {phase} keeps the system row discoverable"
                    );
                    assert_eq!(app.known_account(&id).as_ref(), Some(&system));
                    assert_eq!(app.default_account(provider), system);
                    assert!(
                        app.default_account_choices()
                            .iter()
                            .find(|(p, _)| *p == provider)
                            .unwrap()
                            .1
                            .iter()
                            .any(|choice| choice.id == id && choice.selected)
                    );
                    assert!(
                        app.automation_account_choices()
                            .iter()
                            .any(|choice| choice.id == id)
                    );
                    if phase == 1 {
                        let Outcome::Failed(message) = produced else {
                            panic!(
                                "sparse/malformed quota must use the actual transient completion"
                            );
                        };
                        assert!(!message.is_empty());
                        assert_eq!(
                            (
                                state.usage().snapshot.clone(),
                                state.usage().identity.clone(),
                                state.usage().present
                            ),
                            retained,
                            "{provider:?} {case}"
                        );
                        assert_eq!(state.usage().failure.as_deref(), Some(message.as_str()));
                        assert_eq!(state.schedule().failures(), 1);
                        assert!(!state.schedule().should_probe(
                            Trigger::Focus,
                            finished + schedule::BACKOFF_BASE - 1,
                            true
                        ));
                        assert!(state.schedule().should_probe(
                            Trigger::Focus,
                            finished + schedule::BACKOFF_BASE,
                            true
                        ));
                        assert!(state.schedule().manual_ready(finished));
                        assert_eq!(app.account_ui.catalog(provider), retained_catalog.as_ref());
                        assert!(app.automatic_account(&current).is_none());
                        if known {
                            let previous = state.usage().snapshot.as_ref().unwrap();
                            assert_eq!(previous.observed_at, prior);
                            assert!(!previous.windows.is_empty());
                            assert!(previous.plan.is_some() && previous.credits.is_some());
                            assert!(state.usage().identity.is_some() && state.usage().present);
                            assert!(app.account_ui.shown_in_switcher(state));
                            assert_eq!(app.account_ui.account_origin(state), None);
                            assert!(app.provider_chip(provider, finished, false).is_some());
                            assert!(
                                chip(state, "Fixture system", finished, AccountUsageDisplay::Left)
                                    .usage_fraction
                                    .is_some()
                            );
                        } else {
                            assert!(
                                state.usage().snapshot.is_none()
                                    && state.usage().identity.is_none()
                            );
                            assert!(!state.usage().present);
                        }
                    } else {
                        let Outcome::Answered {
                            identity,
                            snapshot,
                            catalog,
                        } = produced
                        else {
                            panic!("current valid quota must recover through the real finisher");
                        };
                        assert_eq!(snapshot.status, UsageStatus::Ok);
                        assert_eq!(snapshot.source, UsageSource::Probe);
                        assert_eq!(snapshot.observed_at, observed_at);
                        assert!(!snapshot.windows.is_empty());
                        assert!(snapshot.plan.is_some() && snapshot.credits.is_some());
                        assert_eq!(state.usage().snapshot.as_ref(), Some(&*snapshot));
                        assert_eq!(state.usage().identity, identity);
                        assert!(state.usage().present && state.usage().failure.is_none());
                        assert_eq!(state.schedule().failures(), 0);
                        assert_eq!(app.account_ui.catalog(provider), catalog.as_deref());
                        assert!(app.account_ui.shown_in_switcher(state));
                        assert!(app.provider_chip(provider, finished, false).is_some());
                        assert_eq!(app.automatic_account(&current).unwrap().id(), id);
                    }
                }
            }
        }
    }

    #[test]
    fn figures_that_land_while_forecasting_are_forecast_again() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        app.account_ui.cache = Some(Cache::at(directory.path()));
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 910);
        let recipe = recipe_on(&app, &id);
        let _ = app.update(Message::AccountUi(Action::OpenPane));
        assert!(app.account_ui.forecasting, "opening the pane forecasts");
        let _ = app.account_reported(
            Provider::Claude,
            &recipe,
            vec![(claude_report(0.43), now_ms())],
        );
        assert!(
            app.account_ui.forecast_again,
            "a reading during a round asks for another"
        );
        let _ = app.update(Message::AccountUi(Action::Forecasted(Arc::default())));
        assert!(app.account_ui.forecasting && !app.account_ui.forecast_again);
        let _ = app.update(Message::AccountUi(Action::Forecasted(Arc::default())));
        assert!(!app.account_ui.forecasting);
        // With no round in flight, a reading starts one.
        let _ = app.account_reported(
            Provider::Claude,
            &recipe,
            vec![(claude_report(0.5), now_ms())],
        );
        assert!(app.account_ui.forecasting);
    }

    fn claude_report(used: f64) -> LiveReport {
        LiveReport::Claude(
            account::claude::parse_rate_limit_event(&serde_json::json!({
                "status": "allowed",
                "unifiedWindows": {"five_hour": {"utilization": used, "resetsAt": 1_790_119_800}},
            }))
            .unwrap(),
        )
    }

    /// A conversation launched on `account`, as its recipe records it.
    fn recipe_on(app: &Cagents, account: &AccountId) -> LaunchRecipe {
        let state = app.account_ui.account(account).unwrap();
        let mut recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: state.account.provider.executable().into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/w"),
            environment: BTreeMap::new(),
        };
        if let Some((variable, home)) = state.account.probe_environment() {
            recipe
                .environment
                .insert(variable.into(), home.display().to_string());
        }
        recipe
    }

    #[test]
    fn model_catalog_clock_rollback_preserves_newer_current_observations() {
        let now: Millis = 1_000_000;
        let catalog = |observed_at, id: &str| Catalog {
            observed_at,
            models: vec![crate::chat::Model {
                id: id.into(),
                label: id.into(),
                reasoning: Vec::new(),
            }],
            default_model: None,
            reasoning_defaults: Default::default(),
        };
        for provider in [Provider::Claude, Provider::Codex, Provider::Omp] {
            let mut state = State::default();
            assert!(state.take_catalog(provider, catalog(now - 1, "newer"), now));
            assert!(!state.take_catalog(
                provider,
                catalog(now - schedule::CLOCK_SLACK - 2, "delayed"),
                now,
            ));
            assert_eq!(state.catalog(provider).unwrap().models[0].id, "newer");

            assert!(state.take_catalog(
                provider,
                catalog(now + schedule::CLOCK_SLACK, "within-slack"),
                now,
            ));
            assert!(!state.take_catalog(provider, catalog(now, "older"), now));
            assert_eq!(
                state.catalog(provider).unwrap().models[0].id,
                "within-slack"
            );

            assert!(state.take_catalog(
                provider,
                catalog(now + schedule::CLOCK_SLACK + 1, "pre-rollback"),
                now,
            ));
            assert!(state.take_catalog(provider, catalog(now, "current"), now));
            assert_eq!(state.catalog(provider).unwrap().models[0].id, "current");
        }
    }

    #[test]
    fn model_catalog_clock_rollback_recovers_through_each_admitted_source() {
        let model = |id: &str| crate::chat::Model {
            id: id.into(),
            label: id.into(),
            reasoning: Vec::new(),
        };
        let catalog = |observed_at, id: &str| Catalog {
            observed_at,
            models: vec![model(id)],
            default_model: None,
            reasoning_defaults: Default::default(),
        };
        for provider in [Provider::Claude, Provider::Codex] {
            for source in ["loaded", "probe", "live"] {
                let mut app = context_inspector_test_app(false);
                assert!(app.account_ui.cache.is_none());
                assert!(app.account_ui.store.is_none());
                let id = app.account_ui.add_managed_fixture(provider, 1938);
                let now = now_ms();
                let before_rollback = now + 10 * schedule::CLOCK_SLACK;
                // The window's last event still belongs to the old clock;
                // every actual callback must supply its own fresh event time.
                app.account_ui.now_ms = before_rollback;
                assert!(app.account_ui.take_catalog(
                    provider,
                    catalog(before_rollback, "pre-rollback"),
                    before_rollback,
                ));

                let task = match source {
                    "loaded" => app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
                        generation: app.account_ui.discovery_generation,
                        registry: Ok(app.account_ui.registry.clone()),
                        restored: Vec::new(),
                        catalogs: BTreeMap::from([(provider, catalog(now, "current").into())]),
                        installed: BTreeMap::new(),
                        provisional: false,
                    })))),
                    "probe" => {
                        let ticket = app
                            .account_ui
                            .begin_probe_for_test(&id, Trigger::Focus, now);
                        app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                            Outcome::Answered {
                                identity: None,
                                snapshot: Box::new(UsageSnapshot::state(
                                    UsageStatus::Ok,
                                    "probe after clock rollback",
                                    now,
                                )),
                                catalog: Some(catalog(now, "current").into()),
                            },
                            false,
                        ))))
                    }
                    "live" => app.observe_listed_models(provider, vec![model("current")], None),
                    _ => unreachable!(),
                };
                // Apply the actual reducers, but never poll a provider, cache,
                // registry or other asynchronous effect in this fixture.
                drop(task);
                assert_eq!(
                    app.account_ui.catalog(provider).unwrap().models[0].id,
                    "current",
                    "{provider:?} {source}"
                );
            }
        }
    }

    #[test]
    fn a_new_acp_conversation_keeps_other_models_reasoning_in_the_draft_catalog() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let mut app = context_inspector_test_app(false);
        app.account_ui.cache = Some(cache.clone());
        let provider = Provider::Muse;
        let spark = |levels: &[&str]| crate::chat::Model {
            id: "spark".into(),
            label: "Spark".into(),
            reasoning: levels.iter().map(|level| (*level).into()).collect(),
        };
        let wonder = crate::chat::Model {
            id: "wonder".into(),
            label: "Wonder".into(),
            reasoning: Vec::new(),
        };
        let snapshot = |spark, reported: &str, observed_at| crate::chat::Snapshot {
            models: vec![spark, wonder.clone()],
            reasoning_observed_at: Some(BTreeMap::from([(reported.into(), observed_at)]).into()),
            ..Default::default()
        };

        let _ = app.observe_chat_catalog(provider, &snapshot(spark(&["xhigh"]), "spark", 10));
        let _ = app.observe_chat_catalog(provider, &snapshot(spark(&[]), "wonder", 20));
        let draft_catalog = app.account_ui.catalog(provider).unwrap().clone();
        assert_eq!(draft_catalog.models, [spark(&["xhigh"]), wonder.clone()]);

        let pending = app.account_ui.take_live_catalogs();
        store_live(&cache, Vec::new(), pending);
        assert_eq!(cache.catalogs(now_ms())[&provider], draft_catalog);

        let _ = app.observe_chat_catalog(provider, &snapshot(spark(&[]), "spark", 30));
        assert_eq!(
            app.account_ui.catalog(provider).unwrap().models,
            [spark(&[]), wonder.clone()]
        );
    }

    /// The models each provider lists come from the cache at startup, from
    /// probes and from running conversations; the newest list wins, and one a
    /// conversation listed reaches other windows through the cache.
    #[test]
    fn listed_models_are_kept_newest_first_and_shared() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let mut app = context_inspector_test_app(false);
        app.account_ui.cache = Some(cache.clone());
        let managed = app.account_ui.add_managed_fixture(Provider::Codex, 3);
        let model = |id: &str| crate::chat::Model {
            id: id.into(),
            label: id.into(),
            reasoning: Vec::new(),
        };
        let catalog = |observed_at, id: &str| Catalog {
            models: vec![model(id)],
            observed_at,
            default_model: None,
            reasoning_defaults: Default::default(),
        };
        let now = now_ms();
        let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: app.account_ui.discovery_generation,
            registry: Ok(app.account_ui.registry.clone()),
            restored: Vec::new(),
            catalogs: BTreeMap::from([(Provider::Codex, catalog(now - 10_000, "cached").into())]),
            installed: BTreeMap::new(),
            provisional: false,
        }))));
        let listed = |app: &Cagents, provider| {
            app.account_ui
                .catalog(provider)
                .map(|catalog| catalog.models[0].id.clone())
        };
        assert_eq!(listed(&app, Provider::Codex).as_deref(), Some("cached"));

        // A probe's list replaces an older one, and is not written again:
        // the probe cached it.
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "ok", now - 5_000);
        snapshot.source = UsageSource::Probe;
        let ticket = app
            .account_ui
            .begin_probe_for_test(&managed, Trigger::Focus, now_ms());
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                identity: None,
                snapshot: Box::new(snapshot.clone()),
                catalog: Some(catalog(now - 5_000, "probed").into()),
            },
            false,
        ))));
        assert_eq!(listed(&app, Provider::Codex).as_deref(), Some("probed"));
        assert!(app.account_ui.catalogs_unsaved.is_empty());
        // An older list, from another window's cache, does not rewind it.
        assert!(
            !app.account_ui
                .take_catalog(Provider::Codex, catalog(1, "older"), now)
        );

        // A conversation's list is newer still, and is queued for the cache.
        let _ = app.observe_listed_models(Provider::Omp, Vec::new(), None);
        assert!(app.account_ui.catalog(Provider::Omp).is_none(), "no list");
        let _ = app.observe_listed_models(Provider::Codex, vec![model("live")], None);
        assert_eq!(listed(&app, Provider::Codex).as_deref(), Some("live"));
        assert!(app.account_ui.saving_live);
        let catalogs = app.account_ui.take_live_catalogs();
        assert!(app.account_ui.catalogs_unsaved.is_empty());
        store_live(&cache, Vec::new(), catalogs);
        assert_eq!(
            cache.catalogs(now_ms())[&Provider::Codex].models,
            [model("live")]
        );
    }

    /// A Claude report about one model's allowance is not an answer from the
    /// account: it neither renews the reading nor ends a sign-in watch while
    /// the account still reads as signed out. An account-wide report does.
    #[test]
    fn a_claude_model_only_report_does_not_end_a_sign_in_watch() {
        let mut app = context_inspector_test_app(false);
        let managed = app.account_ui.add_managed_fixture(Provider::Claude, 7);
        let recipe = recipe_on(&app, &managed);
        let now = now_ms();
        let observed_at = now - 1_000;
        let state = app.account_ui.account_mut(&managed).unwrap();
        state.usage_for_test().snapshot = Some(UsageSnapshot::state(
            UsageStatus::NeedsLogin,
            "",
            observed_at,
        ));
        state.schedule_for_test().await_login(now);

        let fable = LiveReport::Claude(
            account::claude::parse_rate_limit_event(&serde_json::json!({
                "status": "rejected", "rateLimitType": "seven_day_overage_included",
                "utilization": 1.0, "resetsAt": 1_893_456_000_i64,
            }))
            .unwrap(),
        );
        let _ = app.account_reported(Provider::Claude, &recipe, vec![(fable, now)]);
        let state = app.account_ui.account(&managed).unwrap();
        let snapshot = state.usage().snapshot.as_ref().unwrap();
        assert_eq!(snapshot.status, UsageStatus::NeedsLogin);
        assert_eq!(snapshot.observed_at, observed_at);
        assert!(state.schedule().awaiting_login(now));

        let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.2), now)]);
        let state = app.account_ui.account(&managed).unwrap();
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().status,
            UsageStatus::Ok
        );
        assert!(!state.schedule().awaiting_login(now));
    }

    #[test]
    fn live_codex_percentages_do_not_postpone_a_due_permission_probe() {
        for (allowed, used) in [(true, 100), (false, 10)] {
            for limit_id in ["codex", "codex_bengalfox"] {
                let mut app = context_inspector_test_app(false);
                let managed = app.account_ui.add_managed_fixture(Provider::Codex, 7);
                let recipe = recipe_on(&app, &managed);
                let now = now_ms();
                let observed_at = now - schedule::DISPLAY_STALE_AFTER - 1;
                let probed = account::codex::parse_rate_limits(
                    &serde_json::json!({"ordinaryUsageAllowed": allowed, "rateLimits": {
                        "primary": {"usedPercent": used, "windowDurationMins": 300},
                    }}),
                    observed_at,
                );
                let state = app.account_ui.account_mut(&managed).unwrap();
                state.usage_for_test().snapshot = Some(probed);
                state.schedule_for_test().succeed(observed_at);
                let update = account::codex::parse_update(&serde_json::json!({"rateLimits": {
                    "limitId": limit_id,
                    "primary": {"usedPercent": used, "windowDurationMins": 300},
                }}))
                .unwrap();
                let _ = app.account_reported(
                    Provider::Codex,
                    &recipe,
                    vec![(LiveReport::CodexLimits(update), now)],
                );
                let state = app.account_ui.account(&managed).unwrap();
                assert_eq!(
                    state.usage().snapshot.as_ref().unwrap().observed_at,
                    observed_at
                );
                assert!(state.schedule().should_probe(Trigger::Tick, now, true));
                assert!(state.schedule().should_probe(Trigger::Focus, now, true));
            }
        }
    }

    /// Figures a running conversation reports refine the reading of the
    /// account its launch points at, count as a probe - a focused window's
    /// tick asks every other account that is due, but not that one - and
    /// reach other windows through the cache.
    #[test]
    fn a_conversations_live_figures_refresh_its_account_and_reach_the_cache() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Cache::at(directory.path());
        let mut app = context_inspector_test_app(false);
        app.account_ui.cache = Some(cache.clone());
        app.refresh_ui.focused = true;
        let managed = app.account_ui.add_managed_fixture(Provider::Claude, 7);
        let system = Account::system(Provider::Claude).id();
        let recipe = recipe_on(&app, &managed);
        let now = now_ms();

        // Streamed windows alone are not a reading: the account without one
        // waits for its probe, and nothing is queued for the cache.
        let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.2), now)]);
        let state = app.account_ui.account(&managed).unwrap();
        assert!(state.usage().snapshot.is_none());
        assert!(app.account_ui.live_unsaved.is_empty());

        // A probe long enough ago that the account is due again.
        let mut probed =
            UsageSnapshot::state(UsageStatus::Ok, "", now - 2 * schedule::REFRESH_INTERVAL);
        probed.detail = None;
        probed.plan = Some("max".into());
        let ticket = app
            .account_ui
            .begin_probe_for_test(&managed, Trigger::Focus, now_ms());
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: None,
                snapshot: Box::new(probed),
            },
            false,
        ))));
        let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.43), now)]);
        let state = app.account_ui.account(&managed).unwrap();
        let snapshot = state.usage().snapshot.clone().unwrap();
        assert_eq!(snapshot.source, UsageSource::Live);
        assert_eq!(snapshot.observed_at, now);
        assert!((snapshot.windows[0].used - 0.43).abs() < 1e-6);
        assert_eq!(
            snapshot.plan.as_deref(),
            Some("max"),
            "the probe's plan is kept"
        );
        assert!(
            app.account_ui
                .account(&system)
                .unwrap()
                .usage()
                .snapshot
                .is_none()
        );
        let _ = app.update(Message::AccountUi(Action::Tick));
        let in_flight = |app: &Cagents, id: &AccountId| {
            app.account_ui
                .account(id)
                .unwrap()
                .schedule()
                .in_flight(now_ms())
        };
        assert!(in_flight(&app, &system), "a due account is probed");
        assert!(!in_flight(&app, &managed), "a reported one is not");

        // A report older than what the account shows does not rewind it.
        let _ = app.account_reported(
            Provider::Claude,
            &recipe,
            vec![(claude_report(0.9), now - 1_000)],
        );
        let state = app.account_ui.account(&managed).unwrap();
        assert!((state.usage().snapshot.as_ref().unwrap().windows[0].used - 0.43).abs() < 1e-6);

        // The write is coalesced: queued once, written when it comes due.
        let _ = app.account_reported(
            Provider::Claude,
            &recipe,
            vec![(claude_report(0.5), now + 1)],
        );
        assert!(app.account_ui.saving_live);
        assert_eq!(app.account_ui.live_unsaved.len(), 1);
        let entries = app.account_ui.take_live_entries();
        assert!(app.account_ui.live_unsaved.is_empty());
        store_live(&cache, entries, Vec::new());
        let key = app
            .account_ui
            .account(&managed)
            .unwrap()
            .account
            .cache_key()
            .unwrap();
        let cached = cache.load(now_ms()).remove(&key).unwrap();
        assert!((cached.snapshot.windows[0].used - 0.5).abs() < 1e-6);
        assert_eq!(cached.snapshot.observed_at, now + 1);
        assert_eq!(
            cached.inventory_observed_at,
            Some(now - 2 * schedule::REFRESH_INTERVAL)
        );
    }

    /// The startup load does not wait on the shell: an account whose CLI only
    /// the shell's `PATH` finds is taken as absent at first, and gets its
    /// cached figures once the shell answers - unless a probe answered in
    /// between, which knows better.
    #[test]
    fn an_account_found_on_the_shells_path_gets_its_cached_figures_late() {
        let mut app = context_inspector_test_app(false);
        let claude = Account::system(Provider::Claude).id();
        let codex = Account::system(Provider::Codex).id();
        let now = now_ms();
        let cached = |used| Entry {
            identity: Some(Identity {
                email: Some("account@example.invalid".into()),
                ..Identity::default()
            }),
            inventory_observed_at: Some(now),
            snapshot: UsageSnapshot {
                resets: Vec::new(),
                windows: vec![UsageWindow {
                    key: "five_hour".into(),
                    kind: WindowKind::Session,
                    label: "Session".into(),
                    used,
                    resets_at: None,
                    span_secs: None,
                    binding: false,
                }],
                credits: None,
                status: UsageStatus::Ok,
                ordinary_usage_allowed: None,
                observed_at: now,
                source: UsageSource::Probe,
                plan: None,
                codex_partial_observations: Default::default(),
                codex_plan_observed_at: None,
                plan_display_name: None,
                rate_limit_tier: None,
                detail: None,
            },
        };
        let judged = |present| {
            vec![
                Restored {
                    id: claude.clone(),
                    present,
                    entry: Some(cached(0.3)),
                },
                Restored {
                    id: codex.clone(),
                    present,
                    entry: Some(cached(0.3)),
                },
            ]
        };
        let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: app.account_ui.discovery_generation,
            registry: Ok(Registry::default()),
            restored: judged(false),
            catalogs: BTreeMap::new(),
            installed: BTreeMap::new(),
            provisional: true,
        }))));
        for id in [&claude, &codex] {
            let state = app.account_ui.account(id).unwrap();
            assert!(state.usage().snapshot.is_none());
        }

        let mut probed = cached(0.8).snapshot;
        probed.observed_at = now + 1;
        let ticket = app
            .account_ui
            .begin_probe_for_test(&codex, Trigger::Focus, now_ms());
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: None,
                snapshot: Box::new(probed.clone()),
            },
            false,
        ))));
        let _ = app.update(Message::AccountUi(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners: app.account_ui.discovery_owners(),
            restored: judged(true),
            installed: BTreeMap::new(),
        }));
        let state = app.account_ui.account(&claude).unwrap();
        assert!(state.usage().present);
        let restored = state.usage().snapshot.as_ref().unwrap();
        assert_eq!(restored.source, UsageSource::Cache);
        assert!((restored.windows[0].used - 0.3).abs() < 1e-6);
        assert_eq!(
            app.account_ui
                .account(&codex)
                .unwrap()
                .usage()
                .snapshot
                .as_ref(),
            Some(&probed)
        );
    }

    /// A CLI this process's own `PATH` misses may still be on the shell's, so
    /// it isn't missing until the shell's `PATH` answers (#4377).
    #[test]
    fn a_cli_is_missing_only_once_the_shells_path_answers() {
        let mut app = context_inspector_test_app(false);
        let absent = BTreeMap::from([(Provider::Codex, false)]);
        let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: app.account_ui.discovery_generation,
            registry: Ok(Registry::default()),
            restored: Vec::new(),
            catalogs: BTreeMap::new(),
            installed: absent.clone(),
            provisional: true,
        }))));
        assert!(!app.account_ui.cli_missing(Provider::Codex));
        let _ = app.update(Message::AccountUi(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners: app.account_ui.discovery_owners(),
            restored: Vec::new(),
            installed: absent,
        }));
        assert!(app.account_ui.cli_missing(Provider::Codex));
        assert!(!app.account_ui.cli_missing(Provider::Claude));
    }

    /// A CLI the interface's own `PATH` found but the shell's does not is
    /// not there to ask after all, and a popover open on it closes.
    #[test]
    fn an_account_the_shells_path_rules_out_loses_its_popover() {
        let mut app = context_inspector_test_app(false);
        let claude = Account::system(Provider::Claude).id();
        let judged = |present| {
            vec![Restored {
                id: claude.clone(),
                present,
                entry: None,
            }]
        };
        let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: app.account_ui.discovery_generation,
            registry: Ok(Registry::default()),
            restored: judged(true),
            catalogs: BTreeMap::new(),
            installed: BTreeMap::new(),
            provisional: true,
        }))));
        let _ = app.update(Message::AccountUi(Action::Popover(Some(claude.clone()))));
        assert_eq!(app.account_ui.popover.as_ref(), Some(&claude));
        let _ = app.update(Message::AccountUi(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners: app.account_ui.discovery_owners(),
            restored: judged(false),
            installed: BTreeMap::new(),
        }));
        assert!(!app.account_ui.account(&claude).unwrap().usage().present);
        assert_eq!(app.account_ui.popover, None);
    }

    /// A conversation says its account's login changed: the figures shown
    /// no longer describe it, so the account is asked again at once.
    #[test]
    fn a_changed_login_reported_live_is_checked_at_once() {
        let mut app = context_inspector_test_app(false);
        drop(
            app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
                generation: app.account_ui.discovery_generation,
                registry: Ok(Registry::default()),
                restored: Vec::new(),
                catalogs: BTreeMap::new(),
                installed: BTreeMap::new(),
                provisional: false,
            })))),
        );
        app.refresh_ui.focused = true;
        let id = Account::system(Provider::Codex).id();
        let now = now_ms();
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                catalog: None,
                identity: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::NeedsLogin,
                    "signed out",
                    now,
                )),
            },
            false,
        ))));
        let recipe = recipe_on(&app, &id);
        let login = |chatgpt| {
            LiveReport::CodexLogin(account::codex::LoginUpdate {
                chatgpt,
                plan: None,
            })
        };
        // Still signed out: nothing to ask.
        let _ = app.account_reported(Provider::Codex, &recipe, vec![(login(false), now)]);
        assert!(
            !app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .in_flight(now)
        );
        let _ = app.account_reported(Provider::Codex, &recipe, vec![(login(true), now)]);
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.schedule().in_flight(now_ms()));
        assert!(
            state.probe.pending_for_test().unwrap().force(),
            "a changed login must bypass the recent cached identity and inventory"
        );
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().status,
            UsageStatus::NeedsLogin,
            "the login report is not itself a reading"
        );
    }

    /// An explicit check knows the moment its debounce lifts, and the wake
    /// scheduled for that moment re-reads the clock, which is what re-enables
    /// a failed check's Try again without waiting for the next tick.
    #[test]
    fn a_manual_refreshs_debounce_ends_in_a_wake_that_rereads_the_clock() {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.accounts[0].id.clone();
        let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
        finish_discovery(
            &mut app,
            BTreeMap::from([(Provider::Codex, true), (Provider::Claude, true)]),
        );
        let state = app.account_ui.account(&id).unwrap();
        let ready_at = state.schedule().manual_ready_at().unwrap();
        assert!(!state.schedule().manual_ready(app.account_ui.now_ms));
        app.account_ui.now_ms = 0;
        let _ = app.update(Message::AccountUi(Action::ManualReady));
        assert!(app.account_ui.now_ms >= ready_at - schedule::MANUAL_DEBOUNCE);
    }

    #[test]
    fn the_default_account_is_chosen_renamed_and_offered_to_new_conversations() {
        let mut app = context_inspector_test_app(false);
        let system = Account::system(Provider::Codex);
        let managed = app.account_ui.add_managed_fixture(Provider::Codex, 8);
        assert_eq!(app.default_account(Provider::Codex), system);
        let _ = app.update(Message::AccountUi(Action::SetDefault(managed.clone())));
        assert_eq!(app.default_account(Provider::Codex).id(), managed);
        let choices = app.default_account_choices();
        let codex = &choices
            .iter()
            .find(|(p, _)| *p == Provider::Codex)
            .unwrap()
            .1;
        assert!(
            codex
                .iter()
                .any(|choice| choice.id == managed && choice.selected)
        );

        let _ = app.update(Message::AccountUi(Action::Rename(managed.clone())));
        let _ = app.update(Message::AccountUi(Action::RenameInput("  Work\n".into())));
        let _ = app.update(Message::AccountUi(Action::RenameCommit));
        let state = app.account_ui.account(&managed).unwrap();
        assert_eq!(app.account_ui.display_name(state), "Work");

        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "codex".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/w"),
            environment: BTreeMap::new(),
        };
        let accounts = app
            .chat_accounts(Provider::Codex, &recipe)
            .expect("two accounts are a choice");
        assert_eq!(accounts.choices.len(), 2);
        assert!(accounts.choices.iter().any(|choice| choice.label == "Work"));
        assert!(
            app.chat_accounts(
                Provider::Claude,
                &LaunchRecipe {
                    program: "claude".into(),
                    ..recipe.clone()
                }
            )
            .is_none(),
            "one system account is nothing to choose"
        );

        // Its usage still stands where the account would, with no picker.
        let claude = Account::system(Provider::Claude).id();
        let now = app.account_ui.now_ms;
        let state = app
            .account_ui
            .accounts
            .iter_mut()
            .find(|state| state.account.id() == claude)
            .expect("the system Claude account is listed");
        let mut usage = UsageSnapshot::state(UsageStatus::Ok, "", now);
        usage.windows = vec![UsageWindow {
            key: "session".into(),
            kind: WindowKind::Session,
            label: "Session".into(),
            used: 0.4,
            resets_at: None,
            span_secs: None,
            binding: false,
        }];
        state.usage_for_test().snapshot = Some(usage);
        let accounts = app
            .chat_accounts(
                Provider::Claude,
                &LaunchRecipe {
                    program: "claude".into(),
                    ..recipe
                },
            )
            .expect("a sole account with usage shows it");
        assert!(!accounts.choosable);
        assert_eq!(accounts.gauge.unwrap().label, "Session usage: 60% left");
    }

    #[test]
    fn a_new_shell_pins_the_selected_codex_home_and_keeps_it_after_default_changes() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("codex-home");
        std::fs::create_dir(&home).unwrap();
        let mut app = context_inspector_test_app(false);
        let key = uuid::Uuid::new_v4();
        let mut registry = app.account_ui.registry.clone();
        registry
            .link(
                Provider::Codex,
                key,
                home.clone(),
                None,
                app.account_ui.homes.as_ref(),
                1,
            )
            .unwrap();
        let linked = Account::linked(Provider::Codex, key, home.clone());
        let login = login_launch(
            &linked,
            Path::new("/usr/bin/codex"),
            directory.path().into(),
            false,
        )
        .unwrap();
        assert!(login.unset_environment.contains("CODEX_API_KEY"));
        let system_login = login_launch(
            &Account::system(Provider::Codex),
            Path::new("/usr/bin/codex"),
            directory.path().into(),
            false,
        )
        .unwrap();
        assert!(system_login.unset_environment.is_empty());
        registry.set_default(&linked);
        app.account_ui.set_registry(registry);
        let _ = app.add_terminal(directory.path().to_path_buf());
        let launch = app
            .durable
            .cards
            .iter()
            .find_map(|card| match &card.kind {
                CardKind::Terminal(session) => Some(session.launch.clone()),
                _ => None,
            })
            .expect("a new terminal was recorded");
        assert_eq!(
            launch.environment.get("CODEX_HOME"),
            Some(&home.display().to_string())
        );
        assert!(launch.unset_environment.contains("CODEX_API_KEY"));
        assert!(launch.unset_environment.contains("OPENAI_API_KEY"));
        assert!(!launch.unset_environment.contains("ANTHROPIC_API_KEY"));
        let mut registry = app.account_ui.registry.clone();
        registry.set_default(&Account::system(Provider::Codex));
        app.account_ui.set_registry(registry);
        assert_eq!(
            launch.environment.get("CODEX_HOME"),
            Some(&home.display().to_string())
        );
    }

    #[test]
    fn project_choice_routes_new_shells_and_chats_without_changing_other_projects() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("linked-account-history");
        std::fs::create_dir(&home).unwrap();
        let mut app = app_in_repo();
        let key = uuid::Uuid::new_v4();
        let linked = Account::linked(Provider::Codex, key, home.clone());
        let mut registry = app.account_ui.registry.clone();
        registry
            .link(
                Provider::Codex,
                key,
                home.clone(),
                None,
                app.account_ui.homes.as_ref(),
                1,
            )
            .unwrap();
        registry.set_project_default(&app.sidebar_model.projects[0].repository, &linked);
        app.account_ui.set_registry(registry);
        assert_eq!(
            app.default_account_for_directory(Provider::Codex, Path::new("/repo/subdir")),
            linked
        );
        assert_eq!(
            app.default_account_for_directory(Provider::Codex, Path::new("/other")),
            Account::system(Provider::Codex)
        );

        let _ = app.add_terminal(PathBuf::from("/repo"));
        let shell = app
            .durable
            .cards
            .iter()
            .find_map(|card| match &card.kind {
                CardKind::Terminal(session) => Some(&session.launch),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            shell.environment.get("CODEX_HOME"),
            Some(&home.display().to_string())
        );

        let _ = app.new_native_chat(Provider::Codex, Some(PathBuf::from("/repo")));
        let chat = app
            .durable
            .cards
            .iter()
            .find_map(|card| match &card.kind {
                CardKind::Chat(session) => Some(&session.launch.recipe),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            chat.environment.get("CODEX_HOME"),
            Some(&home.display().to_string())
        );
        app.sidebar_model.projects[0].repository = PathBuf::from("/repo/.git");
        let mut registry = app.account_ui.registry.clone();
        registry.set_project_default(Path::new("/repo/.git"), &linked);
        app.account_ui.set_registry(registry);
        app.sidebar_model.projects[0].worktrees.clear();
        assert_eq!(
            app.default_account_for_directory(Provider::Codex, Path::new("/repo")),
            linked,
            "a channel at the repository root keeps its project choice when no worktree is listed"
        );
    }

    #[test]
    fn accounts_project_uses_the_selected_channel_when_its_workspace_path_is_stale() {
        let mut app = app_in_repo();
        let project = app.sidebar_model.projects[0].id;
        let channel = crate::model::ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                title_source: Default::default(),
                id: channel,
                project_id: project,
                title: "discussion".into(),
                ordinal: 1,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            });
        Arc::make_mut(&mut app.durable).active_channel = Some(channel);
        app.active_workspace = Some(PathBuf::from("/unrelated"));

        assert_eq!(
            app.accounts_project(),
            Some((project, "repo", Path::new("/repo")))
        );

        Arc::make_mut(&mut app.durable).active_channel = None;
        assert_eq!(app.accounts_project(), None);
    }

    #[test]
    fn first_account_load_migrates_a_saved_project_choice_before_new_work_starts() {
        let mut app = app_in_repo();
        let project = app.sidebar_model.projects[0].id;
        let old = format!("version = 3\n[project_defaults.\"{project}\"]\ncodex = \"system\"\n");
        let registry: Registry = toml::from_str(&old).unwrap();
        let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: app.account_ui.discovery_generation,
            registry: Ok(registry),
            restored: Vec::new(),
            catalogs: BTreeMap::new(),
            installed: BTreeMap::new(),
            provisional: false,
        }))));

        assert_eq!(
            app.account_ui
                .registry
                .project_choice(Path::new("/repo"), Provider::Codex),
            Some("system")
        );
    }

    #[test]
    fn delayed_account_save_cannot_restore_an_older_choice_in_the_window() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("config"));
        let first = store
            .update(|registry| {
                registry.set_project_default(Path::new("/repo"), &Account::system(Provider::Codex));
            })
            .unwrap()
            .0;
        let second = store
            .update(|registry| {
                registry
                    .set_project_default(Path::new("/repo"), &Account::system(Provider::Claude));
            })
            .unwrap()
            .0;
        assert!(second.revision() > first.revision());
        let mut state = State::default();
        state.set_registry(second.clone());
        state.set_registry(first);
        assert_eq!(state.registry, second);
    }

    #[test]
    fn linked_homes_with_the_same_login_have_distinct_picker_names() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let mut registry = app.account_ui.registry.clone();
        let mut ids = Vec::new();
        for name in ["codex-personal-1", "codex-personal-2"] {
            let home = directory.path().join(name);
            std::fs::create_dir(&home).unwrap();
            let key = uuid::Uuid::new_v4();
            registry
                .link(
                    Provider::Codex,
                    key,
                    home,
                    None,
                    app.account_ui.homes.as_ref(),
                    1,
                )
                .unwrap();
            registry.observe_identity(
                key,
                &Identity {
                    email: Some("same@example.com".into()),
                    ..Identity::default()
                },
            );
            ids.push(Account::linked(Provider::Codex, key, PathBuf::new()).id());
        }
        app.account_ui.set_registry(registry);
        let names: Vec<String> = ids
            .iter()
            .map(|id| {
                app.account_ui
                    .display_name(app.account_ui.account(id).unwrap())
            })
            .collect();
        assert_ne!(names[0], names[1]);
        assert!(names[0].starts_with("codex-personal-1 · "));
        assert!(names[1].starts_with("codex-personal-2 · "));
        assert!(names.iter().all(|name| name.ends_with("same@example.com")));
    }

    #[test]
    fn only_a_managed_account_can_be_removed_and_only_after_confirming() {
        let mut app = context_inspector_test_app(false);
        let system = signed_out(&mut app);
        let _ = app.update(Message::AccountUi(Action::Remove(system)));
        assert_eq!(app.account_ui.table.confirm_remove, None);
        let managed = app.account_ui.add_managed_fixture(Provider::Claude, 4);
        let _ = app.update(Message::AccountUi(Action::Remove(managed.clone())));
        assert_eq!(app.account_ui.table.confirm_remove.as_ref(), Some(&managed));
        let _ = app.update(Message::AccountUi(Action::RemoveConfirm(managed.clone())));
        assert!(app.account_ui.removing.contains(&managed));
        let mut remaining = app.account_ui.registry.clone();
        remaining.unregister(uuid::Uuid::from_u128(4));
        // Its files could not all be deleted, but it is forgotten: the
        // table follows the registry, and the reader hears about the rest.
        let _ = app.update(Message::AccountUi(Action::Removed {
            id: managed.clone(),
            result: Ok(Box::new((
                remaining,
                Some("its files could not be deleted: busy".into()),
            ))),
        }));
        assert!(app.account_ui.account(&managed).is_none());
        assert!(app.account_ui.removing.is_empty());
        assert!(app.notices.entries.iter().any(|entry| {
            entry
                .notice
                .message
                .contains("could not be removed completely")
        }));
    }

    /// A removal the busy daemon refused removed nothing: the account stays
    /// listed and the notice says so, rather than that it was partly removed.
    #[test]
    fn a_busy_refusal_of_a_removal_keeps_the_account() {
        let mut app = context_inspector_test_app(false);
        let without = app.account_ui.registry.clone();
        let managed = app.account_ui.add_managed_fixture(Provider::Claude, 6);
        let registry = app.account_ui.registry.clone();
        let _ = app.update(Message::AccountUi(Action::Remove(managed.clone())));
        let _ = app.update(Message::AccountUi(Action::RemoveConfirm(managed.clone())));
        assert!(app.account_ui.removing.contains(&managed));
        let name = app
            .account_ui
            .account(&managed)
            .map(|state| app.account_ui.display_name(state))
            .unwrap();
        let _ = app.update(Message::AccountUi(Action::Removed {
            id: managed.clone(),
            result: Err(RequestError::Refused(Refusal::Busy)),
        }));
        assert!(app.account_ui.account(&managed).is_some());
        assert_eq!(app.account_ui.registry, registry);
        assert!(app.account_ui.removing.is_empty());
        let entries = app.notices.recent().collect::<Vec<_>>();
        assert!(
            matches!(entries.as_slice(), [entry] if entry.notice.severity == NoticeSeverity::Warning
                && entry.notice.message == format!("The cagents daemon was busy finishing another operation, so {name} was not removed. Try again in a moment.")),
            "{:?}",
            notice_messages(&app)
        );

        // Trying again once the daemon is free removes it and withdraws the
        // warning, which would otherwise contradict the list.
        let _ = app.update(Message::AccountUi(Action::Removed {
            id: managed.clone(),
            result: Ok(Box::new((without, None))),
        }));
        assert!(app.account_ui.account(&managed).is_none());
        assert!(
            notice_messages(&app).is_empty(),
            "{:?}",
            notice_messages(&app)
        );
    }

    #[test]
    fn removing_an_account_counts_the_cards_open_on_it() {
        let mut app = context_inspector_test_app(false);
        let managed = app.account_ui.add_managed_fixture(Provider::Claude, 5);
        let home = app
            .account_ui
            .account(&managed)
            .and_then(|state| state.account.resolved_home())
            .expect("a managed account has a home");
        let launch = LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/"),
            environment: BTreeMap::from([(
                account::home_variable(Provider::Claude).unwrap().to_owned(),
                home.display().to_string(),
            )]),
        };
        let _ = app.insert_terminal_card(fresh_terminal_session(launch), None);
        let _ = app.update(Message::AccountUi(Action::Remove(managed.clone())));
        assert_eq!(app.account_ui.table.confirm_in_use, 1);
    }

    #[test]
    fn only_a_provider_with_accounts_offers_a_choice_of_them() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.add_managed_fixture(Provider::Claude, 6);
        let recipe = LaunchRecipe {
            unset_environment: Default::default(),
            program: "omp".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/w"),
            environment: BTreeMap::new(),
        };
        assert!(app.chat_accounts(Provider::Omp, &recipe).is_none());
        assert!(app.chat_accounts(Provider::Claude, &recipe).is_some());
    }

    fn pending_login(app: &mut Cagents, key: u128) -> uuid::Uuid {
        let key = uuid::Uuid::from_u128(key);
        app.account_ui.logins.push(Login {
            provider: Provider::Claude,
            key,
            home: PathBuf::from("/cagents-fixture/accounts/claude").join(key.to_string()),
            phase: LoginPhase::Waiting,
            attempts: 0,
            next_check: 0,
            started_at: now_ms(),
            recovered: false,
            after_busy: false,
            duplicate_of: None,
            refusal_noticed: false,
            discard_failures: 0,
            discard_cancelled_code: false,
        });
        key
    }

    fn blocked_codex_login(app: &mut Cagents) -> uuid::Uuid {
        let key = uuid::Uuid::from_u128(618);
        let homes = Homes::at("/cagents-fixture/accounts");
        let mut login = Login::new(Provider::Codex, key, homes.path(Provider::Codex, key));
        login.phase = LoginPhase::CallbackBlocked;
        app.account_ui.logins.push(login);
        app.account_ui.homes = Some(homes);
        key
    }

    fn prepare_blocked_code(app: &mut Cagents, login: uuid::Uuid) -> BlockedCodeRecovery {
        // Keep the real asynchronous preparation unpolled.
        let task = app.update(Message::AccountUi(Action::UseCodeForBlockedLogin(login)));
        assert!(task.units() > 0);
        let LoginPhase::PreparingCode(request) = app.account_ui.logins[0].phase else {
            panic!("the blocked login did not reserve the preparation");
        };
        BlockedCodeRecovery { login, request }
    }

    fn code_home_ready(recovery: BlockedCodeRecovery, key: uuid::Uuid) -> Message {
        Message::AccountUi(Action::HomeReady {
            provider: Provider::Codex,
            device: true,
            recovery: Some(recovery),
            result: Ok((
                key,
                PathBuf::from("/cagents-fixture/accounts/codex").join(key.to_string()),
                "/tools/codex".into(),
                None,
            )),
        })
    }

    #[test]
    fn blocked_code_preparation_belongs_to_one_click_and_one_completion() {
        let mut app = context_inspector_test_app(false);
        let original = blocked_codex_login(&mut app);
        let failure = |recovery| {
            Message::AccountUi(Action::HomeReady {
                provider: Provider::Codex,
                device: true,
                recovery: Some(recovery),
                result: Err("fixture preparation error".into()),
            })
        };
        let first = prepare_blocked_code(&mut app, original);
        let _ = app.update(Message::AccountUi(Action::AddMenu(true)));
        assert_eq!(
            app.update(Message::AccountUi(Action::UseCodeForBlockedLogin(original)))
                .units(),
            0
        );
        assert!(app.account_ui.table.add_menu);
        let _ = app.update(failure(first));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
        assert!(notice_messages(&app)[0].contains("fixture preparation error"));
        let second = prepare_blocked_code(&mut app, original);
        assert_ne!(first.request, second.request);

        let created = uuid::Uuid::from_u128(619);
        assert_eq!(app.update(failure(first)).units(), 0);
        assert_eq!(app.update(code_home_ready(first, created)).units(), 0);
        assert_eq!(
            app.account_ui.logins[0].phase,
            LoginPhase::PreparingCode(second.request)
        );
        assert!(app.account_ui.table.add_menu);
        assert!(app.durable.cards.is_empty());

        let _ = app.update(code_home_ready(second, created));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CodeStarted);
        let code = app.account_ui.logins.last().unwrap();
        assert_eq!((code.key, code.phase), (created, LoginPhase::Waiting));
        let card = app.sign_in_card(code.provider, &code.home).unwrap();
        assert!(matches!(
            &app.card_state(card).unwrap().kind,
            CardKind::Terminal(session) if session.launch.arguments == ["login", "--device-auth"]
        ));
        assert_eq!(app.update(code_home_ready(second, created)).units(), 0);
        let _ = app.update(Message::AccountUi(Action::CancelLogin(original)));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
        assert_eq!(app.account_ui.logins[1].phase, LoginPhase::Waiting);
    }

    #[test]
    fn dismissing_a_blocked_code_preparation_keeps_custody_of_its_late_home() {
        let mut app = context_inspector_test_app(false);
        let original = blocked_codex_login(&mut app);
        let recovery = prepare_blocked_code(&mut app, original);
        let _ = app.update(Message::AccountUi(Action::CancelLogin(original)));
        assert_eq!(
            app.update(Message::AccountUi(Action::CancelLogin(original)))
                .units(),
            0
        );
        assert_eq!(
            app.update(Message::AccountUi(Action::UseCodeForBlockedLogin(original)))
                .units(),
            0
        );
        let _ = app.update(Message::AccountUi(Action::LoginVerified {
            key: original,
            outcome: Outcome::Failed("stale verification".into()),
        }));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key: original,
            result: Ok(Box::new(Settled::Abandoned(None))),
        }));
        assert!(app.account_ui.logins.is_empty());

        let created = uuid::Uuid::from_u128(620);
        let receipt = code_home_ready(recovery, created);
        assert!(app.update(receipt.clone()).units() > 0);
        assert!(app.durable.cards.is_empty());
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
        assert_eq!(app.account_ui.logins[0].key, created);
        assert!(app.account_ui.cancelled_code_preparations.is_empty());
        assert_eq!(app.update(receipt.clone()).units(), 0);

        for expected_phase in [
            LoginPhase::DiscardWaiting,
            LoginPhase::DiscardWaiting,
            LoginPhase::DiscardFailed,
        ] {
            let _ = app.update(Message::AccountUi(Action::LoginSettled {
                key: created,
                result: Err(RequestError::Failed("fixture discard error".into())),
            }));
            assert_eq!(app.account_ui.logins[0].phase, expected_phase);
            if expected_phase == LoginPhase::DiscardWaiting {
                app.account_ui.logins[0].next_check = 0;
                let _ = app.update(Message::AccountUi(Action::LoginTick));
                assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
            }
        }
        assert!(
            app.update(Message::AccountUi(Action::CancelLogin(created)))
                .units()
                > 0
        );
        assert_eq!(app.account_ui.logins[0].discard_failures, 0);
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key: created,
            result: Ok(Box::new(Settled::Abandoned(None))),
        }));
        assert!(app.account_ui.logins.is_empty());
        assert_eq!(app.update(receipt).units(), 0);
        assert!(app.account_ui.logins.is_empty());
    }

    #[test]
    fn a_blocked_code_receipt_keeps_its_source_retryable_if_the_card_cannot_open() {
        let mut app = context_inspector_test_app(false);
        let original = blocked_codex_login(&mut app);
        let recovery = prepare_blocked_code(&mut app, original);
        let created = uuid::Uuid::from_u128(621);
        app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));
        let _ = app.update(code_home_ready(recovery, created));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::CallbackBlocked);
        assert_eq!(app.account_ui.logins[1].key, created);
        assert_eq!(app.account_ui.logins[1].phase, LoginPhase::Discarding);
        assert!(app.durable.cards.is_empty());
    }

    #[test]
    fn a_transient_registration_failure_keeps_the_pending_login_for_retry() {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 104);
        app.account_ui.logins[0].phase = LoginPhase::Settling;
        app.account_ui.logins[0].attempts = 1;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Err(RequestError::Failed(
                "auth terminal is still closing".into(),
            )),
        }));
        let login = &app.account_ui.logins[0];
        assert_eq!(login.key, key);
        assert_eq!(login.phase, LoginPhase::Waiting);
        assert!(login.next_check > now_ms());
    }

    fn notice_messages(app: &Cagents) -> Vec<String> {
        app.notices
            .recent()
            .map(|entry| entry.notice.message.clone())
            .collect()
    }

    /// A busy daemon refused before doing anything, so a sign-in that was
    /// being saved or discarded is sent again as it stands soon, whatever its
    /// attempts, without spending one or asking the home again. The notice
    /// says which of the two waits, once while it waits.
    #[test]
    fn a_busy_refusal_repeats_a_sign_in_request_without_spending_attempts() {
        for (phase, waiting, expected) in [
            (
                LoginPhase::Settling,
                LoginPhase::SaveWaiting,
                "The cagents daemon was busy finishing another operation, so the new Claude Code account was not saved yet. cagents will try again.",
            ),
            (
                LoginPhase::Discarding,
                LoginPhase::DiscardWaiting,
                "The cagents daemon was busy finishing another operation, so the unfinished Claude Code sign-in was not discarded yet. cagents will try again.",
            ),
            // Cancelled while its browser callback was blocked.
            (
                LoginPhase::CallbackBlocked,
                LoginPhase::DiscardWaiting,
                "The cagents daemon was busy finishing another operation, so the unfinished Claude Code sign-in was not discarded yet. cagents will try again.",
            ),
        ] {
            let mut app = context_inspector_test_app(false);
            let key = pending_login(&mut app, 105);
            app.account_ui.logins[0].phase = phase;
            app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS;
            for _ in 0..3 {
                let _ = app.update(Message::AccountUi(Action::LoginSettled {
                    key,
                    result: Err(RequestError::Refused(Refusal::Busy)),
                }));
                let login = &app.account_ui.logins[0];
                assert_eq!(login.key, key);
                assert_eq!(login.phase, waiting);
                assert_eq!(login.attempts, LOGIN_ATTEMPTS);
                let due = login.next_check - now_ms();
                assert!(due > 0 && due <= LOGIN_REFUSED_RETRY, "{due}");
                // Posted once: a dismissal stands while it waits.
                let entries = app.notices.recent().collect::<Vec<_>>();
                assert!(
                    matches!(entries.as_slice(), [entry] if entry.notice.message == expected && entry.repeats == 1),
                    "{:?}",
                    notice_messages(&app)
                );
                // Once due, the same request is sent again as it stands.
                app.account_ui.logins[0].next_check = 0;
                let _ = app.check_logins();
                let sent = if waiting == LoginPhase::DiscardWaiting {
                    LoginPhase::Discarding
                } else {
                    LoginPhase::Settling
                };
                assert_eq!(app.account_ui.logins[0].phase, sent);
                assert_eq!(app.account_ui.logins[0].attempts, LOGIN_ATTEMPTS);
            }
        }
    }

    /// A save that found the login already listed only has the pending entry
    /// left to abandon; a busy refusal sends that again as it stands rather
    /// than asking the home who signed in.
    #[test]
    fn a_busy_refusal_of_a_duplicates_abandon_resends_it() {
        let mut app = context_inspector_test_app(false);
        let existing = app.account_ui.add_managed_fixture(Provider::Claude, 9);
        let key = pending_login(&mut app, 108);
        app.account_ui.logins[0].phase = LoginPhase::Settling;
        app.account_ui.logins[0].attempts = 1;
        for _ in 0..2 {
            let _ = app.update(Message::AccountUi(Action::LoginDuplicateRefused {
                key,
                existing: existing.clone(),
                refusal: Refusal::Busy,
            }));
            let login = &app.account_ui.logins[0];
            assert_eq!(login.phase, LoginPhase::SaveWaiting);
            assert_eq!(login.duplicate_of.as_ref(), Some(&existing));
            app.account_ui.logins[0].next_check = 0;
            let _ = app.check_logins();
            assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Settling);
            assert_eq!(app.account_ui.logins[0].attempts, 1);
        }
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Ok(Box::new(Settled::Duplicate {
                existing,
                registry: None,
            })),
        }));
        assert!(app.account_ui.logins.is_empty());
        assert_eq!(
            notice_messages(&app).len(),
            1,
            "{:?}",
            notice_messages(&app)
        );
        assert!(
            notice_messages(&app)[0].starts_with("That login is already added as"),
            "{:?}",
            notice_messages(&app)
        );
    }

    /// A busy daemon that would not ask a remote home who signed in asked
    /// nothing, so the question is repeated soon at no cost.
    #[test]
    fn a_busy_refusal_to_verify_a_sign_in_spends_no_attempt() {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 107);
        app.account_ui.logins[0].phase = LoginPhase::Verifying;
        app.account_ui.logins[0].attempts = 2;
        let _ = app.update(Message::AccountUi(Action::LoginRefusedBusy(key)));
        let login = &app.account_ui.logins[0];
        assert_eq!(login.phase, LoginPhase::Waiting);
        assert!(login.after_busy);
        assert!(login.next_check <= now_ms() + LOGIN_REFUSED_RETRY);
        let _ = app.verify_login(key);
        assert_eq!(app.account_ui.logins[0].attempts, 2);
        assert!(!app.account_ui.logins[0].after_busy);
    }

    /// Discarding a sign-in that never signed in is not saving an account,
    /// while it is retried or once it is given up.
    #[test]
    fn a_failed_discard_says_the_sign_in_was_not_discarded() {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 106);
        app.account_ui.logins[0].phase = LoginPhase::Discarding;
        app.account_ui.logins[0].attempts = 1;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Err(RequestError::Failed("reply lost".into())),
        }));
        assert_eq!(
            notice_messages(&app),
            [
                "The unfinished Claude Code sign-in could not be discarded yet. cagents will try again."
            ]
        );
        // The same discard is sent again once due, without asking the home.
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::DiscardWaiting);
        assert_eq!(app.account_ui.logins[0].discard_failures, 1);
        assert_eq!(app.account_ui.logins[0].attempts, 1);
        app.account_ui.logins[0].next_check = 0;
        let _ = app.check_logins();
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
        app.account_ui.logins[0].discard_failures = LOGIN_ATTEMPTS - 1;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Err(RequestError::Failed("reply lost".into())),
        }));
        assert!(app.account_ui.logins.is_empty());
        assert_eq!(
            notice_messages(&app),
            ["The unfinished Claude Code sign-in could not be discarded."]
        );
    }

    /// Dismissing a sign-in whose browser callback was blocked discards it.
    /// A failed discard is sent again, rather than returning the row to the
    /// blocked state that needs the person to dismiss it again.
    #[test]
    fn a_failed_discard_of_a_blocked_sign_in_is_retried() {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 109);
        app.account_ui.logins[0].phase = LoginPhase::CallbackBlocked;
        // However often it was asked before its callback was blocked.
        app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS;
        let _ = app.update(Message::AccountUi(Action::CancelLogin(key)));
        // Dismissed once: it says it is discarding and offers no Dismiss, and
        // a second press sends nothing.
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
        let _ = app.update(Message::AccountUi(Action::CancelLogin(key)));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Err(RequestError::Failed("reply lost".into())),
        }));
        let login = &app.account_ui.logins[0];
        assert_eq!(login.phase, LoginPhase::DiscardWaiting);
        assert!(login.next_check > now_ms());
        app.account_ui.logins[0].next_check = 0;
        let _ = app.check_logins();
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Ok(Box::new(Settled::Abandoned(None))),
        }));
        assert!(app.account_ui.logins.is_empty());
        assert!(
            notice_messages(&app).is_empty(),
            "{:?}",
            notice_messages(&app)
        );
    }

    /// A reply for a sign-in that is no longer saving or discarding, such as
    /// a duplicate of one already answered, changes nothing.
    #[test]
    fn a_stale_settle_reply_is_ignored() {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 110);
        app.account_ui.logins[0].phase = LoginPhase::DiscardWaiting;
        app.account_ui.logins[0].next_check = now_ms() + LOGIN_RETRY;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Err(RequestError::Failed("reply lost".into())),
        }));
        let login = &app.account_ui.logins[0];
        assert_eq!(login.phase, LoginPhase::DiscardWaiting);
        assert_eq!(login.discard_failures, 0);
        assert!(
            notice_messages(&app).is_empty(),
            "{:?}",
            notice_messages(&app)
        );
    }

    #[test]
    fn a_cached_identity_with_expired_credentials_keeps_its_home_pending() {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 515);
        app.account_ui
            .registry
            .begin(Provider::Claude, key, now_ms());
        for attempt in 1..=LOGIN_ATTEMPTS {
            app.account_ui.logins[0].next_check = 0;
            let _ = app.check_logins();
            let _ = app.login_verified(
                key,
                Outcome::Answered {
                    catalog: None,
                    identity: Some(Identity {
                        email: Some("cached@example.com".into()),
                        ..Identity::default()
                    }),
                    snapshot: Box::new(UsageSnapshot::state(
                        UsageStatus::NeedsLogin,
                        "expired credentials",
                        NOW,
                    )),
                },
            );
            assert!(app.account_ui.registry.find(key).is_none());
            assert!(
                app.account_ui
                    .registry
                    .pending()
                    .iter()
                    .any(|pending| pending.key == key)
            );
            if attempt < LOGIN_ATTEMPTS {
                assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Waiting);
            }
        }
        assert!(
            app.account_ui.logins.is_empty(),
            "stop retrying without discarding the pending home"
        );
    }

    fn answered(identity: Option<&str>, status: UsageStatus) -> Outcome {
        Outcome::Answered {
            catalog: None,
            identity: identity.map(|email| Identity {
                email: Some(email.into()),
                ..Identity::default()
            }),
            snapshot: Box::new(UsageSnapshot::state(status, "fixture", NOW)),
        }
    }

    #[test]
    fn a_signed_in_home_settles_a_sign_in_the_daemon_cannot_be_asked_about() {
        // The daemon holds only the terminal's account of a blocked callback.
        // It not answering says nothing about a home that did sign in.
        let unreachable = || Some("Resource temporarily unavailable".to_owned());
        let signed_in = answered(Some("new@example.com"), UsageStatus::Ok);
        assert_eq!(
            with_callback_unread(unreachable(), signed_in.clone()),
            signed_in
        );

        // A signed-out home is what a blocked callback leaves too, so it is
        // asked again rather than deleted as a cancelled sign-in.
        for signed_out in [
            answered(None, UsageStatus::NeedsLogin),
            answered(Some("cached@example.com"), UsageStatus::NeedsLogin),
        ] {
            assert_eq!(
                with_callback_unread(unreachable(), signed_out.clone()),
                Outcome::Failed("Resource temporarily unavailable".into())
            );
            assert_eq!(with_callback_unread(None, signed_out.clone()), signed_out);
        }
        assert_eq!(
            with_callback_unread(unreachable(), Outcome::Busy),
            Outcome::Busy
        );
    }

    #[test]
    fn a_sign_in_that_cannot_be_confirmed_is_retried_then_left_pending() {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 14);
        for attempt in 1..=LOGIN_ATTEMPTS {
            app.account_ui.logins[0].next_check = 0;
            let _ = app.update(Message::AccountUi(Action::LoginTick));
            assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Verifying);
            assert_eq!(app.account_ui.logins[0].attempts, attempt);
            let _ = app.update(Message::AccountUi(Action::LoginVerified {
                key,
                outcome: Outcome::Failed("not now".into()),
            }));
            if attempt < LOGIN_ATTEMPTS {
                let login = &app.account_ui.logins[0];
                assert_eq!(login.phase, LoginPhase::Waiting);
                assert!(login.next_check > now_ms(), "it waits before asking again");
            }
        }
        // Never discarded: its home may hold a login that simply could not
        // be confirmed, and the next start asks again.
        assert!(app.account_ui.logins.is_empty());
        assert!(
            app.notices
                .entries
                .iter()
                .any(|entry| entry.notice.message.contains("check again"))
        );
    }

    #[test]
    fn sign_ins_left_pending_are_taken_up_only_when_no_window_can_still_run_them() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.homes = Some(Homes::at("/cagents-fixture/accounts"));
        let now = now_ms();
        let (young, old) = (uuid::Uuid::from_u128(21), uuid::Uuid::from_u128(22));
        let mut registry = app.account_ui.registry.clone();
        registry.begin(Provider::Codex, young, now - 60_000);
        registry.begin(Provider::Claude, old, now - 2 * RECOVER_AFTER);
        app.account_ui.set_registry(registry);
        app.recover_logins();
        let keys: Vec<_> = app
            .account_ui
            .logins
            .iter()
            .map(|login| login.key)
            .collect();
        assert_eq!(keys, [old], "a recent sign-in may be another window's");
        assert!(app.account_ui.logins[0].recovered);

        // Signed out, but younger than a sign-in can last: left alone.
        let _ = app.update(Message::AccountUi(Action::LoginTick));
        let _ = app.update(Message::AccountUi(Action::LoginVerified {
            key: old,
            outcome: Outcome::Answered {
                catalog: None,
                identity: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::NeedsLogin,
                    "signed out",
                    now,
                )),
            },
        }));
        assert!(app.account_ui.logins.is_empty());
        assert_eq!(app.account_ui.registry.pending().len(), 2);
    }

    #[test]
    fn a_sign_in_whose_terminal_is_gone_is_verified_and_a_failed_one_forgotten() {
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 11);
        // No card shows the login's terminal: it was closed.
        let _ = app.update(Message::AccountUi(Action::LoginTick));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Verifying);
        let _ = app.update(Message::AccountUi(Action::LoginVerified {
            key,
            outcome: Outcome::Answered {
                catalog: None,
                identity: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::NeedsLogin,
                    "signed out",
                    NOW,
                )),
            },
        }));
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::Discarding);
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Ok(Box::new(Settled::Abandoned(None))),
        }));
        assert!(app.account_ui.logins.is_empty());
        assert!(app.account_ui.registry.registered().is_empty());
    }

    #[test]
    fn a_verified_sign_in_joins_the_accounts_with_its_figures() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.alias_addresses_for_test();
        let key = pending_login(&mut app, 12);
        let mut registry = app.account_ui.registry.clone();
        registry
            .register(
                registry::Registered {
                    key,
                    provider: Provider::Claude,
                    linked_home: None,
                    label: None,
                    email: Some("new@example.com".into()),
                    organization: None,
                    added_at: NOW,
                },
                &[],
            )
            .unwrap();
        app.account_ui.homes = Some(Homes::at("/cagents-fixture/accounts"));
        let identity = Identity {
            email: Some("new@example.com".into()),
            organization: None,
            plan: Some("max".into()),
            disputed_by: None,
        };
        app.account_ui.logins[0].phase = LoginPhase::Settling;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Ok(Box::new(Settled::Registered {
                registry,
                identity: Some(identity.clone()),
                snapshot: Some(Box::new(UsageSnapshot::state(UsageStatus::Ok, "", NOW))),
            })),
        }));
        assert!(app.account_ui.logins.is_empty());
        let state = app
            .account_ui
            .accounts
            .iter()
            .find(|state| state.account.registry_key() == Some(key))
            .expect("the account is listed");
        assert!(state.usage().present);
        assert_eq!(state.usage().identity.as_ref(), Some(&identity));
        let alias = app.account_ui.display_address("new@example.com");
        assert_eq!(app.account_ui.display_name(state), alias);
        assert!(
            app.notices
                .recent()
                .any(|entry| entry.notice.message == format!("{alias} was added."))
        );
    }

    #[test]
    fn relinking_a_chat_opens_accounts_with_the_saved_home_prefilled_and_focused() {
        let mut app = context_inspector_test_app(false);
        let home = "/fixture/accounts/agy/original".to_owned();
        let _ = app.update(Message::AccountUi(Action::RelinkAntigravityHome(
            home.clone(),
        )));
        assert!(app.utility_card(&CardKind::Accounts).is_some());
        assert_eq!(
            app.account_ui.table.link.as_ref(),
            Some(&(Provider::Antigravity, home))
        );
        // The pane's own focus operation must land on the path input. A
        // separate request would compete with the pane taking the keyboard.
        let focus = app.open_utility_card(CardKind::Accounts);
        assert_eq!(
            crate::app::tests::focused(&app, focus),
            Some(table::link_id())
        );
    }

    /// Repeating a link to a listed home closes the form without claiming to
    /// have added another account.
    #[test]
    fn a_recovered_link_says_the_home_is_already_listed() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let home = home.canonicalize().unwrap();
        let link = |registry: &mut Registry, key| {
            registry.link(Provider::Codex, key, home.clone(), None, None, 1)
        };
        let notice = |before: Registry, after: Registry, key| {
            let mut app = context_inspector_test_app(false);
            app.account_ui.set_registry(before);
            let _ = app.update(Message::AccountUi(Action::LinkStart(Provider::Codex)));
            let _ = app.update(Message::AccountUi(Action::LinkReady {
                key,
                result: Ok(Box::new(after)),
            }));
            assert!(app.account_ui.table.link.is_none());
            app.notices
                .recent()
                .map(|entry| entry.notice.message.clone())
                .collect::<Vec<_>>()
        };
        let empty = Registry::default();
        let mut listed = empty.clone();
        let key = link(&mut listed, uuid::Uuid::new_v4()).unwrap();
        assert_eq!(
            notice(empty, listed.clone(), key),
            ["Existing account home added."]
        );
        let mut repeated = listed.clone();
        assert_eq!(link(&mut repeated, uuid::Uuid::new_v4()), Ok(key));
        assert_eq!(
            notice(listed.clone(), repeated, key),
            ["That account home is already listed."]
        );
        // An archived home is hidden, so restoring it reads as added.
        let mut archived = listed;
        assert!(archived.archive_duplicate(key, &Account::system(Provider::Codex)));
        let mut restored = archived.clone();
        assert_eq!(link(&mut restored, uuid::Uuid::new_v4()), Ok(key));
        assert_eq!(
            notice(archived, restored, key),
            ["Existing account home added."]
        );
    }

    /// A failed link says why, and stops saying it once the reader gives up
    /// on the link.
    #[test]
    fn cancelling_a_failed_link_withdraws_its_error() {
        let mut app = context_inspector_test_app(false);
        let _ = app.update(Message::AccountUi(Action::LinkStart(Provider::Claude)));
        let _ = app.update(Message::AccountUi(Action::LinkReady {
            key: uuid::Uuid::new_v4(),
            result: Err(RequestError::Failed(
                "no credentials in that directory".into(),
            )),
        }));
        let notices = app
            .notices
            .recent()
            .map(|entry| entry.notice.message.as_str())
            .collect::<Vec<_>>();
        assert_eq!(notices, ["Could not use that account home."]);
        let _ = app.update(Message::AccountUi(Action::LinkCancel));
        assert!(app.notices.is_empty());
    }

    #[tokio::test]
    async fn a_local_antigravity_link_checks_the_version_before_saving() {
        const CHILD: &str = "CAGENTS_LOCAL_ANTIGRAVITY_LINK_TEST";
        let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
            use std::os::unix::fs::PermissionsExt;

            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let program = root.join("agy");
            std::fs::write(
                &program,
                "#!/bin/sh\n[ \"$1\" = --version ] && read -r version < \"$HOME/agy-version\" && printf '%s\\n' \"$version\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "app::account_ui::app_tests::a_local_antigravity_link_checks_the_version_before_saving",
                ])
                .env_clear()
                .env(CHILD, root)
                .env("HOME", root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("XDG_STATE_HOME", root.join("state"))
                .env("XDG_RUNTIME_DIR", root)
                .env("TMPDIR", root)
                .env("PATH", root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        };
        probe::set_fixture_search_path(root.clone().into_os_string());
        let home = root.join("existing");
        std::fs::create_dir(&home).unwrap();
        let home = home.canonicalize().unwrap();
        let store = Store::at(root.join("registry"));
        let homes = Homes::at(root.join("accounts"));
        let before = store.load().unwrap();
        let mut app = context_inspector_test_app(false);
        app.account_ui = State::new(None, Some(store.clone()), Some(homes)).into();
        drop(app.update(Message::AccountUi(Action::LinkStart(Provider::Antigravity))));
        drop(app.update(Message::AccountUi(Action::LinkInput(
            home.to_str().unwrap().to_owned(),
        ))));
        let draft = app.account_ui.table.link.clone();

        std::fs::write(root.join("agy-version"), "1.5.21\n").unwrap();
        let refused = lifecycle_message(app.update(Message::AccountUi(Action::LinkCommit))).await;
        drop(app.update(refused));
        assert_eq!(store.load().unwrap(), before);
        assert_eq!(app.account_ui.table.link, draft);
        assert!(!app.account_ui.table.linking);
        assert!(app.notices.recent().any(|entry| {
            entry.notice.details.as_deref() == Some(antigravity::ACCOUNT_HOME_UNSUPPORTED)
        }));

        std::fs::write(root.join("agy-version"), "1.5.22\n").unwrap();
        let linked = lifecycle_message(app.update(Message::AccountUi(Action::LinkCommit))).await;
        drop(app.update(linked));
        assert!(app.account_ui.table.link.is_none());
        assert!(store.load().unwrap().accounts(None).iter().any(|account| {
            account.provider == Provider::Antigravity
                && account.is_linked()
                && account.resolved_home().as_deref() == Some(home.as_path())
        }));
    }

    /// A link the busy daemon refused added and read nothing: the form stays
    /// open to add it again, and the notice says so rather than that the
    /// home could not be used.
    #[test]
    fn a_busy_refusal_of_a_link_keeps_the_form() {
        let mut app = context_inspector_test_app(false);
        let _ = app.update(Message::AccountUi(Action::LinkStart(Provider::Codex)));
        let link = app.account_ui.table.link.clone();
        assert!(link.is_some());
        let _ = app.update(Message::AccountUi(Action::LinkReady {
            key: uuid::Uuid::new_v4(),
            result: Err(RequestError::Refused(Refusal::Busy)),
        }));
        assert_eq!(app.account_ui.table.link, link);
        assert!(!app.account_ui.table.linking);
        assert_eq!(
            notice_messages(&app),
            [
                "The cagents daemon was busy finishing another operation, so the account home was not added. Try again in a moment."
            ]
        );
    }

    /// Another window held the account list past the daemon's patience, so
    /// nothing was added, removed or saved. Each notice says that, not that
    /// the daemon was busy or that the request failed, and keeps the state a
    /// retry needs.
    #[test]
    fn a_held_account_list_refusal_says_so_and_keeps_what_a_retry_needs() {
        use crate::account::remote::ListHeld;
        fn refused<T>(held: ListHeld) -> Result<T, RequestError> {
            Err(RequestError::Refused(Refusal::AccountList(held)))
        }

        let mut app = context_inspector_test_app(false);
        let managed = app.account_ui.add_managed_fixture(Provider::Claude, 6);
        let registry = app.account_ui.registry.clone();
        let name = app
            .account_ui
            .account(&managed)
            .map(|state| app.account_ui.display_name(state))
            .unwrap();
        let _ = app.update(Message::AccountUi(Action::Remove(managed.clone())));
        let _ = app.update(Message::AccountUi(Action::RemoveConfirm(managed.clone())));
        let _ = app.update(Message::AccountUi(Action::Removed {
            id: managed.clone(),
            result: refused(ListHeld::Registry),
        }));
        assert!(app.account_ui.account(&managed).is_some());
        assert_eq!(app.account_ui.registry, registry);
        let entries = app.notices.recent().collect::<Vec<_>>();
        assert!(
            matches!(entries.as_slice(), [entry] if entry.notice.severity == NoticeSeverity::Warning
                && entry.notice.message == format!("Another window was saving the account list, so {name} was not removed. Try again in a moment.")),
            "{:?}",
            notice_messages(&app)
        );

        let mut app = context_inspector_test_app(false);
        let _ = app.update(Message::AccountUi(Action::LinkStart(Provider::Codex)));
        let link = app.account_ui.table.link.clone();
        let _ = app.update(Message::AccountUi(Action::LinkReady {
            key: uuid::Uuid::new_v4(),
            result: refused(ListHeld::Lifecycle),
        }));
        assert_eq!(app.account_ui.table.link, link);
        assert_eq!(
            notice_messages(&app),
            [
                "Another window was changing accounts, or an agent was starting on one, so the account home was not added. Try again in a moment."
            ]
        );

        let mut app = context_inspector_test_app(false);
        let _ = app.update(Message::AccountUi(Action::RemoteHomeReady(
            Provider::Codex,
            refused(ListHeld::Registry),
        )));
        let entries = app.notices.recent().collect::<Vec<_>>();
        assert!(
            matches!(entries.as_slice(), [entry] if entry.notice.severity == NoticeSeverity::Warning
                && entry.notice.message == "Another window was saving the account list, so no Codex account was added. Try again in a moment."),
            "{:?}",
            notice_messages(&app)
        );
        assert!(app.account_ui.logins.is_empty());

        // A save waits and is sent again as it stands, spending no attempt.
        let mut app = context_inspector_test_app(false);
        let key = pending_login(&mut app, 105);
        app.account_ui.logins[0].phase = LoginPhase::Settling;
        app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: refused(ListHeld::Registry),
        }));
        let login = &app.account_ui.logins[0];
        assert_eq!(login.phase, LoginPhase::SaveWaiting);
        assert_eq!(login.attempts, LOGIN_ATTEMPTS);
        assert_eq!(
            notice_messages(&app),
            [
                "Another window was saving the account list, so the new Claude Code account was not saved yet. cagents will try again."
            ]
        );

        // A preference change, such as a default or a rename, keeps the
        // accounts as the device has them.
        let mut app = context_inspector_test_app(false);
        let registry = app.account_ui.registry.clone();
        let _ = app.update(Message::AccountUi(Action::Saved {
            origin: RegistrySaveOrigin::Requested,
            result: refused(ListHeld::Registry),
        }));
        assert_eq!(app.account_ui.registry, registry);
        let entries = app.notices.recent().collect::<Vec<_>>();
        assert!(
            matches!(entries.as_slice(), [entry] if entry.notice.severity == NoticeSeverity::Warning
                && entry.notice.message == "Another window was saving the account list, so the change to your accounts was not saved. Try again in a moment."),
            "{:?}",
            notice_messages(&app)
        );
    }

    #[test]
    fn only_requested_account_save_failures_survive_the_daemon_health_banner() {
        let health = crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::UNIX_EPOCH,
        };
        let mut app = context_inspector_test_app(false);
        let reason = "the daemon closed the connection before responding";
        for (origin, expected) in [
            (RegistrySaveOrigin::Background, false),
            (RegistrySaveOrigin::Requested, true),
        ] {
            drop(app.update_account_ui(Action::Saved {
                origin,
                result: Err(RequestError::Failed(reason.into())),
            }));
            let notice = app.status.take().expect("the save outcome is reported");
            app.report_notice_under(notice, &health);
            assert_eq!(
                app.notices
                    .recent()
                    .any(|entry| entry.notice.message.contains(reason)),
                expected
            );
        }
    }

    /// A sign-in recovered from an earlier run is taken up quietly, but once
    /// this run has reported on it, giving up on it says so rather than
    /// leaving the report that cagents is still trying.
    #[test]
    fn a_recovered_sign_in_given_up_replaces_its_retry_warning() {
        for reported in [false, true] {
            let mut app = context_inspector_test_app(false);
            let key = pending_login(&mut app, 15);
            app.account_ui.logins[0].recovered = true;
            if reported {
                app.account_ui.logins[0].phase = LoginPhase::Settling;
                app.account_ui.logins[0].attempts = 1;
                let _ = app.update(Message::AccountUi(Action::LoginSettled {
                    key,
                    result: Err(RequestError::Failed("reply lost".into())),
                }));
                assert_eq!(app.notices.len(), 1);
            }
            app.account_ui.logins[0].attempts = LOGIN_ATTEMPTS - 1;
            app.account_ui.logins[0].next_check = 0;
            let _ = app.update(Message::AccountUi(Action::LoginTick));
            let _ = app.update(Message::AccountUi(Action::LoginVerified {
                key,
                outcome: Outcome::Failed("not now".into()),
            }));
            assert!(app.account_ui.logins.is_empty());
            let notices = app
                .notices
                .recent()
                .map(|entry| entry.notice.message.as_str())
                .collect::<Vec<_>>();
            if reported {
                let gave_up = "Claude Code could not say which account signed in.";
                assert!(
                    matches!(notices.as_slice(), [message] if message.starts_with(gave_up)),
                    "{notices:?}"
                );
            } else {
                assert!(notices.is_empty(), "{notices:?}");
            }
        }
    }

    /// Each retry of a sign-in's save replaces the warning before it, and the
    /// save that lands replaces the warning with a confirmation.
    #[test]
    fn a_saved_sign_in_replaces_its_retry_warning() {
        let mut app = context_inspector_test_app(false);
        // Confirmations count down only in the foreground window.
        app.refresh_ui.focused = true;
        let key = pending_login(&mut app, 14);
        for (attempt, error) in [(1, "auth terminal is still closing"), (2, "reply lost")] {
            app.account_ui.logins[0].phase = LoginPhase::Settling;
            app.account_ui.logins[0].attempts = attempt;
            let _ = app.update(Message::AccountUi(Action::LoginSettled {
                key,
                result: Err(RequestError::Failed(error.into())),
            }));
        }
        assert_eq!(
            app.notices.len(),
            1,
            "a retry replaces the warning before it"
        );
        let mut registry = app.account_ui.registry.clone();
        registry
            .register(
                registry::Registered {
                    key,
                    provider: Provider::Claude,
                    linked_home: None,
                    label: None,
                    email: Some("new@example.com".into()),
                    organization: None,
                    added_at: NOW,
                },
                &[],
            )
            .unwrap();
        // The retry verified the home again and is saving it.
        app.account_ui.logins[0].phase = LoginPhase::Settling;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Ok(Box::new(Settled::Registered {
                registry,
                identity: None,
                snapshot: None,
            })),
        }));
        let notices = app
            .notices
            .recent()
            .map(|entry| (entry.notice.severity, entry.notice.message.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            notices,
            [(
                crate::app::NoticeSeverity::Success,
                "A Claude Code account was added."
            )]
        );
        // The confirmation retires on its own.
        let due = app
            .notices
            .next_expiry()
            .expect("a confirmation has a deadline");
        app.notices.expire(due);
        assert!(app.notices.is_empty());
    }

    #[test]
    fn a_duplicate_sign_in_is_reported_and_not_listed() {
        let mut app = context_inspector_test_app(false);
        let system = signed_out(&mut app);
        let key = pending_login(&mut app, 13);
        app.account_ui.logins[0].phase = LoginPhase::Settling;
        let _ = app.update(Message::AccountUi(Action::LoginSettled {
            key,
            result: Ok(Box::new(Settled::Duplicate {
                existing: system,
                registry: None,
            })),
        }));
        assert!(app.account_ui.logins.is_empty());
        assert!(app.account_ui.registry.registered().is_empty());
        assert!(
            app.notices
                .entries
                .iter()
                .any(|entry| entry.notice.message.contains("already added")),
            "the reader is told which account it duplicates"
        );
    }

    /// What Omp would have recorded for one login's five-hour window.
    fn recorded(service: &str, email: &str, used: f64, recorded_at: Millis) -> omp::Row {
        omp::Row {
            recorded_at: recorded_at as i64,
            service: service.into(),
            account_key: format!("oauth|email:{email}"),
            email: Some(email.into()),
            limit_id: "primary".into(),
            label: Some("5 Hour".into()),
            window_label: Some("5 Hours".into()),
            used_fraction: Some(used),
            status: Some("ok".into()),
            resets_at: None,
        }
    }

    fn brokered(app: &Cagents) -> Vec<&AccountState> {
        app.account_ui
            .accounts
            .iter()
            .filter(|state| state.account.is_brokered())
            .collect()
    }

    #[test]
    fn omps_accounts_come_and_go_with_its_record_and_are_only_read() {
        let mut app = context_inspector_test_app(false);
        let now = now_ms();
        let both = omp::accounts(
            [
                recorded("openai-codex", "b@example.com", 0.5, now - 2_000),
                recorded("anthropic", "a@example.com", 0.25, now - 1_000),
            ],
            now,
        );
        let _ = app.update(Message::AccountUi(Action::OmpRead(History::Read(
            both.clone(),
        ))));
        let listed = brokered(&app);
        assert_eq!(listed.len(), 2);
        let (anthropic, codex) = (listed[0].id.clone(), listed[1].id.clone());
        // The login Omp used last leads, as the status bar's chip.
        assert_eq!(
            app.account_ui.display_name(listed[0]),
            "Anthropic · a@example.com"
        );
        assert!(listed.iter().all(|state| state.usage().present));
        let snapshot = listed[0].usage().snapshot.as_ref().unwrap();
        assert_eq!(snapshot.source, UsageSource::Recorded);
        assert_eq!(snapshot.windows[0].used, 0.25);
        assert!(app.status_bar().is_some());
        assert!(app.provider_chip(Provider::Omp, now, false).is_some());
        // Omp names and forgets its own accounts.
        let _ = app.update(Message::AccountUi(Action::Remove(anthropic.clone())));
        assert_eq!(app.account_ui.table.confirm_remove, None);
        let _ = app.update(Message::AccountUi(Action::Rename(anthropic.clone())));
        assert_eq!(app.account_ui.table.rename, None);
        // A record that cannot be read keeps what was read before it.
        let _ = app.update(Message::AccountUi(Action::OmpRead(History::Unreadable(
            "Omp's usage record is damaged".into(),
        ))));
        let state = app.account_ui.account(&anthropic).unwrap();
        assert!(state.usage().snapshot.is_some());
        assert_eq!(
            state.usage().failure.as_deref(),
            Some("Omp's usage record is damaged")
        );
        // A login the record no longer lists goes, and a read clears the
        // failure of those that stay.
        let _ = app.update(Message::AccountUi(Action::Popover(Some(codex.clone()))));
        let _ = app.update(Message::AccountUi(Action::OmpRead(History::Read(
            both.into_iter()
                .filter(|brokered| brokered.account.id() == anthropic)
                .collect(),
        ))));
        assert!(app.account_ui.account(&codex).is_none());
        assert_eq!(app.account_ui.popover, None);
        assert_eq!(
            app.account_ui.account(&anthropic).unwrap().usage().failure,
            None
        );
        let _ = app.update(Message::AccountUi(Action::OmpRead(History::Missing)));
        assert!(brokered(&app).is_empty());
        assert!(app.account_ui.omp.accounts.is_empty());
    }

    #[test]
    fn omps_record_is_read_while_someone_looks_but_not_straight_after_a_read() {
        let now = 1_000_000;
        let mut record = OmpRecord::default();
        assert!(!record.due(Trigger::Manual, now, true), "nowhere to read");
        record.database = Some(PathBuf::from("/nonexistent/agent.db"));
        assert!(record.due(Trigger::Tick, now, true));
        assert!(!record.due(Trigger::Tick, now, false));
        assert!(record.due(Trigger::Manual, now, false));
        record.read_at = Some(now);
        assert!(!record.due(Trigger::Focus, now + OMP_REREAD - 1, true));
        assert!(record.due(Trigger::Tick, now + OMP_REREAD, true));
        assert!(record.due(Trigger::Manual, now + 1, true));
        record.reading = true;
        assert!(!record.due(Trigger::Manual, now + OMP_REREAD, true));
    }

    #[test]
    fn refreshing_one_of_omps_accounts_reads_the_record_for_all_of_them() {
        let mut app = context_inspector_test_app(false);
        let now = now_ms();
        let _ = app.update(Message::AccountUi(Action::OmpRead(History::Read(
            omp::accounts(
                [
                    recorded("anthropic", "a@example.com", 0.25, now - 1_000),
                    recorded("xai-oauth", "c@example.com", 0.1, now - 3_000),
                ],
                now,
            ),
        ))));
        let id = brokered(&app)[0].id.clone();
        // A record that is no longer there is found out by the read.
        app.account_ui.omp.database = Some(PathBuf::from("/nonexistent/agent.db"));
        let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
        assert!(app.account_ui.omp.reading);
        let later = now_ms();
        assert!(brokered(&app).iter().all(
            |state| state.schedule().in_flight(later) && !state.schedule().manual_ready(later)
        ));
        // A second request while the first is being read is the same read.
        let _ = app.update(Message::AccountUi(Action::Refresh(id)));
        assert!(app.account_ui.omp.reading);
        let _ = app.update(Message::AccountUi(Action::OmpRead(History::Missing)));
        assert!(!app.account_ui.omp.reading);
        assert!(brokered(&app).is_empty());
    }

    #[test]
    fn a_record_omp_keeps_in_an_unknown_form_is_reported_before_any_account_is_read() {
        let mut app = context_inspector_test_app(false);
        let problem = "Omp's usage record is in a form cagents does not know";
        let _ = app.update(Message::AccountUi(Action::OmpRead(History::Unreadable(
            problem.into(),
        ))));
        assert!(brokered(&app).is_empty());
        assert_eq!(app.account_ui.omp_problem(), Some(problem));
        let _ = app.update(Message::AccountUi(Action::OmpRead(History::Missing)));
        assert_eq!(app.account_ui.omp_problem(), None);
    }

    /// A tick reads the record every few seconds, and a check that lands in
    /// milliseconds is not worth showing that often.
    #[test]
    fn a_tick_reads_omps_record_without_showing_a_check_under_way() {
        let mut app = context_inspector_test_app(false);
        let now = now_ms();
        let _ = app.update(Message::AccountUi(Action::OmpRead(History::Read(
            omp::accounts(
                [recorded("anthropic", "a@example.com", 0.25, now - 1_000)],
                now,
            ),
        ))));
        app.refresh_ui.focused = true;
        app.account_ui.omp.database = Some(PathBuf::from("/nonexistent/agent.db"));
        app.account_ui.omp.read_at = None;
        assert!(app.read_omp(Trigger::Tick, now).is_some());
        assert!(app.account_ui.omp.reading);
        let state = brokered(&app)[0];
        assert!(!state.schedule().in_flight(now) && state.schedule().manual_ready(now));
    }

    #[test]
    fn omps_record_is_read_at_start_apart_from_the_accounts_and_before_focus() {
        let mut app = context_inspector_test_app(false);
        app.refresh_ui.focused = false;
        app.account_ui.omp.database = Some(PathBuf::from("/nonexistent/agent.db"));
        let _ = app.load_accounts();
        assert!(app.account_ui.omp.reading);
        let _ = app.load_accounts();
        assert!(
            app.read_omp(Trigger::Manual, now_ms()).is_none(),
            "a read under way is not started again"
        );
    }
    #[test]
    fn account_popover_header_reserves_actions_before_long_plan_metadata() {
        use iced::advanced::{clipboard, mouse};
        use iced::runtime::{UserInterface, user_interface::Cache};
        let mut renderer = crate::app::tests::headless_renderer();
        for plan in ["pro".to_owned(), "unrecognized_provider_plan_".repeat(64)] {
            let mut app = context_inspector_test_app(false);
            app.window_height = 600.0;
            let shown = app.account_ui.add_managed_fixture(Provider::Claude, 9913);
            let mut usage = UsageSnapshot::state(UsageStatus::Ok, "fixture", NOW);
            usage.plan = Some(plan.clone());
            app.account_ui
                .account_mut(&shown)
                .unwrap()
                .usage_for_test()
                .snapshot = Some(usage);
            let account = app.account_ui.account(&shown).unwrap();
            let content = app.account_popover_body(
                Provider::Claude,
                vec![app.account_details(account, NOW, Placement::Popover)],
            );
            let mut ui = UserInterface::build(
                content,
                iced::Size::new(320.0, 600.0),
                Cache::new(),
                &mut renderer,
            );
            ui.draw(
                &mut renderer,
                &cosmic::theme::active(),
                &iced::advanced::renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
            let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
            let control = |label: &str| {
                let found = tree
                    .root()
                    .iter()
                    .chain(tree.children())
                    .filter(|node| node.node().label() == Some(label))
                    .collect::<Vec<_>>();
                assert_eq!(
                    found.len(),
                    1,
                    "one actual {label} control for plan {plan:?}"
                );
                let bounds = found[0].node().bounds().expect("control geometry");
                iced::Rectangle {
                    x: bounds.x0 as f32,
                    y: bounds.y0 as f32,
                    width: (bounds.x1 - bounds.x0) as f32,
                    height: (bounds.y1 - bounds.y0) as f32,
                }
            };
            // Usage keeps itself current: the header offers no refresh.
            assert!(
                tree.root()
                    .iter()
                    .chain(tree.children())
                    .all(|node| node.node().label() != Some("Check now")),
                "no refresh control for plan {plan:?}"
            );
            let popout = control("Open in the Accounts pane");
            {
                let bounds = popout;
                assert!(
                    bounds.x.is_finite() && bounds.y.is_finite(),
                    "finite target: {bounds:?}"
                );
                assert_eq!(
                    bounds.width,
                    design::COMPACT_CONTROL_SIZE,
                    "full target for {plan:?}"
                );
                assert_eq!(bounds.height, design::COMPACT_CONTROL_SIZE);
                assert!(
                    bounds.x >= 0.0
                        && bounds.x + bounds.width <= 320.0
                        && bounds.y >= 0.0
                        && bounds.y + bounds.height <= 600.0,
                    "target stays inside actual320px popup: {bounds:?}"
                );
            }
            let point = popout.center();
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            assert!(
                matches!(messages.as_slice(), [Message::AccountUi(Action::OpenPane)]),
                "actual long-plan popout callbacks: {messages:?}"
            );
        }
    }

    /// The popover's figures keep themselves current, so its footer says
    /// only how old they are and whether a check runs. A failed check is
    /// the one place it offers to ask again, and not while one runs.
    #[test]
    fn the_account_popover_says_how_old_figures_are_and_offers_try_again_only_on_failure() {
        use iced::advanced::{clipboard, mouse};
        use iced::runtime::{UserInterface, user_interface::Cache};
        let mut renderer = crate::app::tests::headless_renderer();
        let mut app = context_inspector_test_app(false);
        app.window_height = 600.0;
        let shown = app.account_ui.add_managed_fixture(Provider::Codex, 9914);
        let mut usage = UsageSnapshot::state(UsageStatus::Ok, "fixture", NOW - 3 * 60_000);
        usage.windows = vec![UsageWindow {
            key: "session".into(),
            kind: WindowKind::Session,
            label: "Session".into(),
            used: 0.4,
            resets_at: None,
            span_secs: None,
            binding: false,
        }];
        app.account_ui
            .account_mut(&shown)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(usage);
        let mut render = |app: &Cagents| {
            let account = app.account_ui.account(&shown).unwrap();
            let content = app.account_popover_body(
                Provider::Codex,
                vec![app.account_details(account, NOW, Placement::Popover)],
            );
            let mut ui = UserInterface::build(
                content,
                iced::Size::new(320.0, 600.0),
                Cache::new(),
                &mut renderer,
            );
            ui.draw(
                &mut renderer,
                &cosmic::theme::active(),
                &iced::advanced::renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
            let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
            let labels = tree
                .root()
                .iter()
                .chain(tree.children())
                .filter_map(|node| {
                    let bounds = node.node().bounds()?;
                    Some((
                        node.node().label()?.to_owned(),
                        iced::Point::new(
                            ((bounds.x0 + bounds.x1) / 2.0) as f32,
                            ((bounds.y0 + bounds.y1) / 2.0) as f32,
                        ),
                    ))
                })
                .collect::<Vec<_>>();
            let retry = labels
                .iter()
                .find(|(label, _)| label == "Try again")
                .map(|(_, point)| *point);
            let messages = retry.map(|point| {
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[
                        iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
                        iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    ],
                    mouse::Cursor::Available(point),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                messages
            });
            (
                labels
                    .into_iter()
                    .map(|(label, _)| label)
                    .collect::<Vec<_>>(),
                messages,
            )
        };

        let (labels, retry) = render(&app);
        assert!(
            labels.iter().any(|label| label == "Updated 3 min ago"),
            "{labels:?}"
        );
        assert!(
            retry.is_none(),
            "current figures offer no check: {labels:?}"
        );
        assert!(!labels.iter().any(|label| label == "Check now"));

        let state = app.account_ui.account_mut(&shown).unwrap();
        state.usage_for_test().failure = Some("Codex did not answer".into());
        let (labels, retry) = render(&app);
        assert!(
            labels
                .iter()
                .any(|label| label == "Last check failed: Codex did not answer")
        );
        assert!(
            matches!(
                retry.as_deref(),
                Some([Message::AccountUi(Action::Refresh(id))]) if *id == shown
            ),
            "a failed check offers Try again: {labels:?} {retry:?}"
        );

        app.account_ui
            .account_mut(&shown)
            .unwrap()
            .schedule_for_test()
            .start(Trigger::Tick, NOW);
        let (labels, retry) = render(&app);
        assert!(
            labels
                .iter()
                .any(|label| label == "Updated 3 min ago · checking…"),
            "{labels:?}"
        );
        assert!(retry.is_none(), "no Try again while a check runs");

        // With no figures to date, the failure itself says a check runs.
        app.account_ui
            .account_mut(&shown)
            .unwrap()
            .usage_for_test()
            .snapshot = None;
        let (labels, retry) = render(&app);
        assert!(
            labels.iter().any(|label| label == "Checking again…"),
            "{labels:?}"
        );
        assert!(retry.is_none());
    }

    /// With no refresh control, an Accounts pane that comes back into view
    /// in the focused window catches up as a return to the window does: it
    /// finds the accounts again, then reads those whose figures are older
    /// than a return accepts. One already in view, one whose figures are
    /// fresh, and a window in the background read nothing.
    #[test]
    fn an_accounts_pane_coming_back_into_view_reads_what_a_return_would() {
        const MINUTE: Millis = 60_000;
        let mut app = context_inspector_test_app(false);
        app.settings.show_status_bar = false;
        app.active_workspace = Some("/repo".into());
        let registry = app.account_ui.registry.clone();
        drop(app.update(Message::AccountUi(Action::RegistryLoaded(Ok(registry)))));
        app.refresh_ui.focused = true;
        let installed = BTreeMap::from([(Provider::Codex, true), (Provider::Claude, true)]);
        let _ = app.update(Message::AccountUi(Action::OpenPane));
        finish_discovery(&mut app, installed.clone());
        // Every read under way answers with figures `age` old.
        let answer = |app: &mut Cagents, age: Millis| {
            let read_at = now_ms() - age;
            let ids = app
                .account_ui
                .accounts
                .iter()
                .map(|state| state.id.clone())
                .collect::<Vec<_>>();
            for id in ids {
                if let Some(request) = app.account_ui.pending_probe_for_test(&id) {
                    drop(
                        app.update(Message::AccountUi(Action::ProbeFinished(request.answered(
                            Outcome::Answered {
                                identity: None,
                                catalog: None,
                                snapshot: Box::new(UsageSnapshot::state(
                                    UsageStatus::Ok,
                                    "fixture",
                                    read_at,
                                )),
                            },
                            false,
                        )))),
                    );
                }
                let state = app.account_ui.account_mut(&id).unwrap();
                state.queued = None;
                state.schedule_for_test().succeed(read_at);
            }
        };
        let reading = |app: &Cagents| {
            let now = now_ms();
            app.account_ui
                .accounts
                .iter()
                .filter(|state| state.schedule().in_flight(now))
                .count()
        };
        for _ in 0..3 {
            drop(app.new_native_chat(Provider::Codex, Some("/repo".into())));
        }
        let hide = |app: &mut Cagents| {
            app.workspace.resize_viewport(600.0);
            app.workspace.native_scroll(100_000.0, 600.0);
            assert!(!app.accounts_pane_on_screen());
            drop(app.catch_up_panes_shown_again());
        };
        let show = |app: &mut Cagents| {
            app.workspace.resize_viewport(2_400.0);
            app.workspace.native_scroll(0.0, 2_400.0);
            assert!(app.accounts_pane_on_screen());
            app.catch_up_panes_shown_again()
        };
        answer(&mut app, 6 * MINUTE);
        assert_eq!(reading(&app), 0);

        // A window in the background reads nothing while it stays there.
        hide(&mut app);
        app.refresh_ui.focused = false;
        let generation = app.account_ui.discovery_generation;
        assert!(show(&mut app).is_none());
        assert_eq!(app.account_ui.discovery_generation, generation);
        assert_eq!(reading(&app), 0);

        // Figures a return to the window would read are read once the pane
        // is in view in the focused window, after the accounts are found
        // again; not before, and not again while it stays in view.
        app.refresh_ui.focused = true;
        drop(
            app.catch_up_panes_shown_again()
                .expect("the pane catches up"),
        );
        assert!(app.account_ui.discovery_generation > generation);
        assert_eq!(reading(&app), 0, "found again before anything is read");
        finish_discovery(&mut app, installed.clone());
        assert!(reading(&app) > 0, "stale figures are read");
        assert!(
            app.catch_up_panes_shown_again().is_none(),
            "a pane already in view waits for its tick"
        );

        // Figures fresher than a return accepts are left alone, and with
        // nothing to read the accounts are not looked for either.
        answer(&mut app, 4 * MINUTE);
        hide(&mut app);
        let generation = app.account_ui.discovery_generation;
        drop(show(&mut app));
        assert_eq!(app.account_ui.discovery_generation, generation);
        assert_eq!(reading(&app), 0, "fresh figures are not read again");

        // Coming back to the window and so to the pane looks once, there.
        hide(&mut app);
        answer(&mut app, 6 * MINUTE);
        app.refresh_ui.focused = false;
        drop(app.accounts_focus_changed(false, false));
        drop(app.catch_up_panes_shown_again());
        app.refresh_ui.focused = true;
        drop(app.accounts_focus_changed(true, true));
        let generation = app.account_ui.discovery_generation;
        app.workspace.resize_viewport(2_400.0);
        app.workspace.native_scroll(0.0, 2_400.0);
        drop(app.catch_up_panes_shown_again());
        assert_eq!(app.account_ui.discovery_generation, generation);
        finish_discovery(&mut app, installed);
        assert!(reading(&app) > 0, "the return reads stale figures once");
    }

    #[test]
    fn account_popover_scroll_reaches_last_account_inside_short_window() {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        struct Metrics {
            bounds: iced::Rectangle,
            content: iced::Rectangle,
            y: f32,
        }
        impl Operation for Metrics {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn scrollable(
                &mut self,
                _: Option<&widget::Id>,
                bounds: iced::Rectangle,
                content: iced::Rectangle,
                translation: iced::Vector,
                _: &mut dyn iced::advanced::widget::operation::scrollable::Scrollable,
            ) {
                self.bounds = bounds;
                self.content = content;
                self.y = translation.y;
            }
        }
        let mut app = context_inspector_test_app(false);
        app.window_height = 600.0;
        let shown = app.account_ui.add_managed_fixture(Provider::Codex, 9910);
        for key in [9911, 9912] {
            app.account_ui.add_managed_fixture(Provider::Codex, key);
        }
        app.account_ui
            .account_mut(&shown)
            .unwrap()
            .usage_for_test()
            .identity = Some(Identity {
            email: Some("other-reported-login@example.test".into()),
            organization: None,
            plan: None,
            disputed_by: None,
        });
        let mut usage = UsageSnapshot::state(UsageStatus::Ok, "", NOW);
        usage.windows = [("session", 0.35), ("weekly", 0.55)]
            .into_iter()
            .map(|(key, used)| UsageWindow {
                key: key.into(),
                kind: account::WindowKind::Session,
                label: key.into(),
                used,
                resets_at: Some(i64::try_from(NOW + 86_400_000).unwrap()),
                span_secs: Some(5 * 3_600),
                binding: false,
            })
            .collect();
        app.account_ui
            .account_mut(&shown)
            .unwrap()
            .usage_for_test()
            .snapshot = Some(usage);
        let account = app.account_ui.account(&shown).unwrap();
        let mut element = app.account_popover_body(
            Provider::Codex,
            vec![
                app.account_details(account, NOW, Placement::Popover),
                design::horizontal_rule(),
                app.account_switcher(Provider::Codex, &shown, NOW),
            ],
        );
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1440.0, 600.0)),
        );
        assert!(node.size().height <= 600.0 - CHIP_HEIGHT);
        let mut measured = Metrics {
            bounds: iced::Rectangle::default(),
            content: iced::Rectangle::default(),
            y: 0.0,
        };
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut measured);
        assert!(
            measured.content.height > measured.bounds.height,
            "fixture exercises overflow"
        );
        let mut bottom = iced::advanced::widget::operation::scrollable::scroll_to::<()>(
            widget::Id::new("account-popover-codex"),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(f32::MAX),
            },
        );
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut bottom);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut measured);
        assert!(measured.y > 0.0);
        assert!(
            (measured.content.height - measured.y - measured.bounds.height).abs() < 1.0,
            "the final account reaches the visible viewport bottom"
        );
    }

    fn finish_discovery(app: &mut Cagents, installed: BTreeMap<Provider, bool>) {
        let restored = app
            .account_ui
            .accounts
            .iter()
            .filter(|state| !state.account.is_brokered())
            .map(|state| Restored {
                id: state.id.clone(),
                present: installed.get(&state.account.provider) == Some(&true),
                entry: None,
            })
            .collect();
        let _ = app.update(Message::AccountUi(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners: app.account_ui.discovery_owners(),
            restored,
            installed,
        }));
    }

    #[test]
    fn opening_and_returning_to_accounts_rediscovers_without_starting_a_probe_first() {
        let mut app = context_inspector_test_app(false);
        app.settings.show_status_bar = false;
        app.account_ui.installed.insert(Provider::Codex, false);
        // Startup's authoritative registry read admits automatic probes
        // before the window is focused.
        let registry = app.account_ui.registry.clone();
        drop(app.update(Message::AccountUi(Action::RegistryLoaded(Ok(registry)))));
        assert!(app.account_ui.registry_ready);
        app.refresh_ui.focused = true;
        let before = app.account_ui.discovery_generation;
        let _ = app.update(Message::AccountUi(Action::OpenPane));
        assert!(app.account_ui.discovery_generation > before);
        assert!(
            app.account_ui
                .accounts
                .iter()
                .all(|state| !state.schedule().in_flight(now_ms()))
        );
        finish_discovery(
            &mut app,
            BTreeMap::from([(Provider::Codex, true), (Provider::Claude, true)]),
        );
        assert_eq!(
            app.account_ui.provider_status(Provider::Codex),
            "Installed · sign in to get started"
        );
        assert!(
            app.account_ui
                .accounts
                .iter()
                .any(|state| state.schedule().in_flight(now_ms()))
        );
        let generation = app.account_ui.discovery_generation;
        let _ = app.accounts_focus_changed(false, false);
        assert_eq!(app.account_ui.discovery_generation, generation);
        let _ = app.accounts_focus_changed(true, true);
        assert!(app.account_ui.discovery_generation > generation);
        finish_discovery(
            &mut app,
            BTreeMap::from([(Provider::Codex, false), (Provider::Claude, true)]),
        );
        assert_eq!(
            app.account_ui.provider_status(Provider::Codex),
            "CLI not found on PATH"
        );
    }

    #[test]
    fn explicit_refresh_waits_for_current_discovery_and_keeps_coalesced_manual_intent() {
        let mut app = context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let claude = Account::system(Provider::Claude).id();
        let codex = Account::system(Provider::Codex).id();
        for id in [&claude, &codex] {
            let state = app.account_ui.account_mut(id).unwrap();
            state.usage_for_test().present = true;
            state.usage_for_test().snapshot =
                Some(UsageSnapshot::state(UsageStatus::Ok, "history", now_ms()));
            state.schedule_for_test().observe(now_ms());
        }
        let _ = app.update(Message::AccountUi(Action::Refresh(claude.clone())));
        let older = app.account_ui.discovery_generation;
        let owners = app.account_ui.discovery_owners();
        let _ = app.update(Message::AccountUi(Action::Refresh(codex.clone())));
        assert!(app.account_ui.discovery_generation > older);
        assert_eq!(app.account_ui.discovery_manual.len(), 2);
        assert!(
            app.account_ui
                .accounts
                .iter()
                .all(|state| !state.schedule().in_flight(now_ms()))
        );
        let _ = app.update(Message::AccountUi(Action::Located {
            generation: older,
            owners,
            restored: Vec::new(),
            installed: BTreeMap::from([(Provider::Codex, false)]),
        }));
        assert_eq!(
            app.account_ui.discovery_manual.len(),
            2,
            "old read cannot spend either refresh"
        );
        finish_discovery(
            &mut app,
            BTreeMap::from([(Provider::Codex, true), (Provider::Claude, true)]),
        );
        assert!(app.account_ui.discovery_manual.is_empty());
        for id in [&claude, &codex] {
            let state = app.account_ui.account(id).unwrap();
            assert!(state.schedule().in_flight(now_ms()));
            assert!(
                !state.schedule().manual_ready(app.account_ui.now_ms),
                "current completion continues the manual, not a cache-eligible focus probe"
            );
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().detail.as_deref(),
                Some("history")
            );
        }
    }

    #[test]
    fn queued_check_now_starts_when_the_running_account_is_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let provider = Provider::Codex;
        let key = uuid::Uuid::from_u128(2226);
        let running = Account::linked(provider, key, directory.path().to_path_buf()).id();
        let requested = Account::system(provider).id();

        for (visible, forgotten_here, another_refresh) in [
            (true, false, false),
            (false, false, false),
            (true, true, false),
            (false, true, false),
            (false, false, true),
        ] {
            let mut app = context_inspector_test_app(false);
            app.settings.show_status_bar = true;
            app.refresh_ui.focused = true;
            app.account_ui.set_cli_for_test(provider, true);
            let mut registry = app.account_ui.registry.clone();
            for provider in Account::PROVIDERS {
                registry.set_default(&Account::system(provider));
            }
            registry
                .link(provider, key, directory.path().to_path_buf(), None, None, 0)
                .unwrap();
            app.account_ui.set_registry(registry.clone());
            let now = now_ms();
            app.account_ui.now_ms = now;
            app.account_ui
                .set_session_usage_fixture(&requested, Some(20.0));
            app.account_ui
                .account_mut(&requested)
                .unwrap()
                .schedule_for_test()
                .observe(now);
            let installed = BTreeMap::from([(provider, true), (Provider::Claude, true)]);
            let task = app.probe_account(&running, Trigger::Manual, now).unwrap();
            drop(task);
            let old = app.account_ui.pending_probe_for_test(&running).unwrap();

            drop(app.update(Message::AccountUi(Action::Refresh(requested.clone()))));
            finish_discovery(&mut app, installed.clone());
            let state = app.account_ui.account(&requested).unwrap();
            assert_eq!(state.queued, Some(Trigger::Manual));
            assert!(state.probe.pending_for_test().is_none());

            app.settings.show_status_bar = visible;
            assert_eq!(app.accounts_surface_visible(), visible);
            registry.unregister(key).unwrap();
            if forgotten_here {
                drop(app.update(Message::AccountUi(Action::Removed {
                    id: running.clone(),
                    result: Ok(Box::new((registry, None))),
                })));
            } else {
                drop(app.update(Message::AccountUi(Action::RegistryLoaded(Ok(registry)))));
                if another_refresh {
                    let claude = Account::system(Provider::Claude).id();
                    drop(app.update(Message::AccountUi(Action::Refresh(claude.clone()))));
                    assert!(app.account_ui.discovery_manual.contains_key(&claude));
                }
                finish_discovery(&mut app, installed);
            }
            assert!(app.account_ui.account(&running).is_none());
            let state = app.account_ui.account(&requested).unwrap();
            let check = state
                .probe
                .pending_for_test()
                .expect("the queued Try again starts even with fresh usage");
            assert_eq!(check.trigger(), Trigger::Manual);
            assert!(check.force());
            assert!(state.queued.is_none());

            drop(app.update(Message::AccountUi(Action::ProbeFinished(
                old.answered(Outcome::Busy, false),
            ))));
            assert!(
                app.account_ui
                    .pending_probe_for_test(&requested)
                    .unwrap()
                    .same(&check)
            );
        }
    }

    #[test]
    fn forgetting_a_running_account_does_not_start_a_hidden_automatic_check() {
        let directory = tempfile::tempdir().unwrap();
        let provider = Provider::Codex;
        let key = uuid::Uuid::from_u128(6869);
        let running = Account::linked(provider, key, directory.path().to_path_buf()).id();
        let waiting = Account::system(provider).id();
        let mut app = context_inspector_test_app(false);
        app.settings.show_status_bar = true;
        app.refresh_ui.focused = true;
        app.account_ui.set_cli_for_test(provider, true);
        let mut registry = app.account_ui.registry.clone();
        for provider in Account::PROVIDERS {
            registry.set_default(&Account::system(provider));
        }
        registry
            .link(provider, key, directory.path().to_path_buf(), None, None, 0)
            .unwrap();
        app.account_ui.set_registry(registry.clone());
        let now = now_ms();
        drop(app.probe_account(&running, Trigger::Manual, now).unwrap());
        assert!(app.probe_account(&waiting, Trigger::Focus, now).is_none());
        assert_eq!(
            app.account_ui.account(&waiting).unwrap().queued,
            Some(Trigger::Focus)
        );

        app.settings.show_status_bar = false;
        assert!(!app.accounts_surface_visible());
        registry.unregister(key).unwrap();
        drop(app.update(Message::AccountUi(Action::Removed {
            id: running.clone(),
            result: Ok(Box::new((registry, None))),
        })));

        assert!(app.account_ui.account(&running).is_none());
        assert!(app.account_ui.pending_probe_for_test(&waiting).is_none());
        assert_eq!(
            app.account_ui.account(&waiting).unwrap().queued,
            Some(Trigger::Focus)
        );
    }

    #[test]
    fn device_account_transport_failure_answers_a_queued_manual_refresh() {
        use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

        for requested in [false, true] {
            let mut app = context_inspector_test_app(false);
            let id = Account::system(Provider::Codex).id();
            if requested {
                let owner = app.account_ui.account(&id).unwrap().owner;
                app.account_ui.discovery_manual.insert(id, owner);
            }
            let generation = app.account_ui.discovery_generation;
            drop(app.update_account_ui(Action::RemoteLoaded(
                generation,
                Err(DAEMON_OUTAGE_ERROR.into()),
            )));
            let notice = app.status.take().unwrap();
            assert!(
                notice
                    .message
                    .starts_with("The device accounts could not be read")
            );
            assert_eq!(notice.replaced_by(&DAEMON_OUTAGE), !requested);
            assert!(app.account_ui.discovery_manual.is_empty());
        }
    }

    #[test]
    fn offstrip_sign_in_transport_failure_answers_cancel_only() {
        use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

        for requested in [false, true] {
            let (mut app, card, source) = offstrip_close_fixture();
            drop(app.update_account_ui(Action::OffstripClosed {
                card,
                requested,
                source: Box::new(source),
                result: Err(DAEMON_OUTAGE_ERROR.into()),
            }));
            let notice = app.status.take().unwrap();
            assert!(
                notice
                    .message
                    .starts_with("The sign-in could not be stopped")
            );
            assert_eq!(notice.replaced_by(&DAEMON_OUTAGE), !requested);
            assert!(app.card_state(card).unwrap().existence.is_open());
        }
    }

    #[test]
    fn device_discovery_updates_cached_presence_before_releasing_manual_usage() {
        use crate::device_service::{AccountSnapshot, Operation};

        let mut app = context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let provider = Provider::Codex;
        let id = Account::system(provider).id();
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = false;
        state.usage_for_test().failure =
            Some(format!("{} is not installed", probe::cli_name(provider)));
        state.usage_for_test().snapshot =
            Some(UsageSnapshot::state(UsageStatus::Ok, "cached", now_ms()));
        let owner = state.owner;
        app.account_ui.installed.insert(provider, false);
        app.account_ui.discovery_manual.insert(id.clone(), owner);
        let unavailable = Account::system(Provider::Claude).id();
        let state = app.account_ui.account_mut(&unavailable).unwrap();
        state.usage_for_test().present = false;
        state.usage_for_test().snapshot = Some(UsageSnapshot::state(
            UsageStatus::Unavailable,
            "no account home",
            now_ms(),
        ));
        app.account_ui.installed.insert(Provider::Claude, true);

        drop(app.load_device_accounts(Operation::AccountsRefresh));
        let generation = app.account_ui.discovery_generation;
        let snapshot = |installed| AccountSnapshot {
            registry: Registry::default(),
            homes: None,
            system_homes: BTreeMap::new(),
            entries: BTreeMap::new(),
            cache_keys: BTreeMap::new(),
            catalogs: BTreeMap::new(),
            installed: BTreeMap::from([(provider, installed), (Provider::Claude, true)]),
            antigravity_bypass_accounts: Default::default(),
            supports_antigravity_resume_policy: true,
            new_agents: None,
            signed_out: Default::default(),
        };
        drop(app.update(Message::AccountUi(Action::RemoteLoaded(
            generation.wrapping_sub(1),
            Ok(Box::new(snapshot(false))),
        ))));
        assert_eq!(app.account_ui.discovery_manual.get(&id), Some(&owner));
        assert_eq!(app.account_ui.installed.get(&provider), Some(&false));

        drop(app.update(Message::AccountUi(Action::RemoteLoaded(
            generation,
            Ok(Box::new(snapshot(true))),
        ))));
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.usage().present);
        assert!(state.usage().failure.is_none());
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().detail.as_deref(),
            Some("cached")
        );
        assert_eq!(app.account_ui.installed.get(&provider), Some(&true));
        assert!(app.account_ui.discovery_manual.is_empty());
        assert!(!state.schedule().manual_ready(app.account_ui.now_ms));

        let state = app.account_ui.account(&unavailable).unwrap();
        assert!(
            !state.usage().present,
            "installed CLI does not establish account presence"
        );
        assert!(!state.probe.inventory_invalidated_for_test());
        assert!(state.usage().absent_since.is_none());
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().status,
            UsageStatus::Unavailable
        );
    }

    #[test]
    fn stale_startup_and_replaced_home_discovery_cannot_reverse_current_presence() {
        let root = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        let (key, id) = linked_logins(&mut app, root.path(), &["fixture@example.test"])
            .pop()
            .unwrap();
        let stale_registry = app.account_ui.registry.clone();
        let stale_generation = app.account_ui.discovery_generation;
        let _ = app.locate_accounts();
        finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, true)]));
        let current = app.account_ui.discovery_generation;
        let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: stale_generation,
            registry: Ok(stale_registry),
            restored: Vec::new(),
            catalogs: BTreeMap::new(),
            installed: BTreeMap::from([(Provider::Codex, false)]),
            provisional: false,
        }))));
        assert_eq!(app.account_ui.discovery_generation, current);
        assert_eq!(app.account_ui.installed.get(&Provider::Codex), Some(&true));
        let owners = app.account_ui.discovery_owners();
        let old_owner = app.account_ui.account(&id).unwrap().owner;
        let replacement = root.path().join("replacement");
        std::fs::create_dir(&replacement).unwrap();
        let mut changed = app.account_ui.registry.clone();
        changed.unregister(key);
        changed
            .link(Provider::Codex, key, replacement, None, None, 2)
            .unwrap();
        let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(changed))));
        assert_ne!(app.account_ui.account(&id).unwrap().owner, old_owner);
        // Equal generation cannot override the complete captured account/home owner vector.
        let _ = app.update(Message::AccountUi(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners,
            restored: Vec::new(),
            installed: BTreeMap::from([(Provider::Codex, false)]),
        }));
        assert_eq!(app.account_ui.installed.get(&Provider::Codex), Some(&true));
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .is_none()
        );

        // Persisted writes have increasing Store revisions. A delayed startup
        // snapshot must not restore the previous home or erase new pending work.
        let homes = Homes::at(root.path().join("managed"));
        let store = Store::at(root.path().join("registry"));
        let old_registry = app.account_ui.registry.clone();
        let (old_registry, ()) = store.update(|registry| *registry = old_registry).unwrap();
        app.account_ui.homes = Some(homes.clone());
        app.account_ui.set_registry(old_registry.clone());
        let old_generation = app.account_ui.discovery_generation;
        let newest_home = root.path().join("newest-home");
        std::fs::create_dir(&newest_home).unwrap();
        store
            .update(|registry| {
                registry.unregister(key);
                registry
                    .link(Provider::Codex, key, newest_home.clone(), None, None, 3)
                    .unwrap();
            })
            .unwrap();
        let (pending_key, _) = store
            .create_pending(&homes, Provider::Claude, 1, || {
                homes.create(Provider::Claude, None)
            })
            .unwrap();
        let current_registry = store.load().unwrap();
        assert!(current_registry.revision() > old_registry.revision());
        let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(
            current_registry.clone(),
        ))));
        let current_owner = app.account_ui.account(&id).unwrap().owner;
        let _ = app.update(Message::AccountUi(Action::Loaded(Box::new(Loaded {
            generation: old_generation,
            registry: Ok(old_registry),
            restored: Vec::new(),
            catalogs: BTreeMap::new(),
            installed: BTreeMap::from([(Provider::Codex, false)]),
            provisional: false,
        }))));
        assert_eq!(app.account_ui.registry, current_registry);
        assert_eq!(app.account_ui.registry, store.load().unwrap());
        assert_eq!(app.account_ui.account(&id).unwrap().owner, current_owner);
        assert_eq!(
            app.account_ui.account(&id).unwrap().account.resolved_home(),
            Some(newest_home)
        );
        assert!(
            app.account_ui
                .registry
                .pending()
                .iter()
                .any(|pending| pending.key == pending_key)
        );
        assert_eq!(app.account_ui.installed.get(&Provider::Codex), Some(&true));
    }

    #[test]
    fn disappearing_cli_keeps_last_usage_but_late_probe_cannot_restore_availability() {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Codex, 909);
        let old = UsageSnapshot::state(UsageStatus::Ok, "last known", now_ms());
        let owner = app.account_ui.account(&id).unwrap().owner;
        {
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().present = true;
            state.usage_for_test().snapshot = Some(old.clone());
        }
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        let _ = app.locate_accounts();
        finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, false)]));
        let state = app.account_ui.account(&id).unwrap();
        assert!(!state.usage().present);
        assert_eq!(state.usage().snapshot.as_ref(), Some(&old));
        assert_eq!(
            state.usage().failure.as_deref(),
            Some("Codex is not installed")
        );
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
            Outcome::Answered {
                identity: Some(Identity::default()),
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::Ok,
                    "late old executable",
                    now_ms(),
                )),
            },
            false,
        ))));
        let state = app.account_ui.account(&id).unwrap();
        assert!(!state.usage().present);
        assert_eq!(state.usage().snapshot.as_ref(), Some(&old));
        assert_eq!(
            state.usage().failure.as_deref(),
            Some("Codex is not installed")
        );
        assert!(!state.schedule().in_flight(now_ms()));
        let manual_before = state.schedule().manual_ready_at();
        app.refresh_ui.focused = true;
        for tick in 1..=3 {
            let now = now_ms() + tick * schedule::REFRESH_INTERVAL;
            assert!(app.probe_account(&id, Trigger::Tick, now).is_none());
            assert!(app.probe_account(&id, Trigger::Focus, now).is_none());
            assert!(app.probe_account(&id, Trigger::Manual, now).is_none());
            let state = app.account_ui.account(&id).unwrap();
            assert!(!state.schedule().in_flight(now));
            assert_eq!(state.schedule().manual_ready_at(), manual_before);
        }
        // An explicit request still refreshes discovery, but missing metadata
        // does not start/abandon a probe or manufacture a manual debounce.
        let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
        finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, false)]));
        assert_eq!(
            app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .manual_ready_at(),
            manual_before
        );
        assert!(
            !app.account_ui
                .account(&id)
                .unwrap()
                .schedule()
                .in_flight(now_ms())
        );
        let _ = app.update(Message::AccountUi(Action::Refresh(id.clone())));
        finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, true)]));
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.usage().present);
        assert!(state.usage().failure.is_none());
        assert_eq!(state.usage().snapshot.as_ref(), Some(&old));
        assert!(
            state.schedule().in_flight(now_ms()),
            "reappearance continues the explicit manual request"
        );
        assert!(state.schedule().manual_ready_at().is_some());
        assert!(!state.schedule().manual_ready(app.account_ui.now_ms));
        assert_eq!(
            state.owner, owner,
            "CLI detection does not replace account ownership"
        );
    }

    #[test]
    fn live_usage_during_cli_absence_keeps_discovery_authority_and_rejects_late_probes() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        app.account_ui.cache = Some(Cache::at(directory.path()));
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 910);
        let recipe = recipe_on(&app, &id);
        let owner = app.account_ui.account(&id).unwrap().owner;
        let account = app.account_ui.account(&id).unwrap().account.clone();
        let registry = app.account_ui.registry.clone();
        let now = now_ms();
        {
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().present = true;
            state.usage_for_test().snapshot = Some(UsageSnapshot::state(
                UsageStatus::Ok,
                "previous usage",
                now - 1,
            ));
        }
        let late = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now);
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .schedule_for_test()
            .await_login(now);
        let _ = app.locate_accounts();
        finish_discovery(&mut app, BTreeMap::from([(Provider::Claude, false)]));
        let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.43), now)]);
        let state = app.account_ui.account(&id).unwrap();
        let live = state.usage().snapshot.clone().unwrap();
        assert_eq!(live.source, UsageSource::Live);
        assert_eq!(live.observed_at, now);
        assert!((live.windows[0].used - 0.43).abs() < 1e-6);
        assert!(
            !state.usage().present,
            "the still-running actor does not rediscover a CLI"
        );
        assert_eq!(
            state.usage().failure.as_deref(),
            Some("Claude Code is not installed")
        );
        assert!(
            !state.schedule().awaiting_login(now),
            "live figures still settle login watching"
        );
        assert!(app.account_ui.live_unsaved.contains(&id));
        assert!(app.account_ui.saving_live);
        assert_eq!(state.account, account);
        assert_eq!(app.account_ui.registry, registry);

        // Rejection depends on discovery, not mutable user-facing diagnostics.
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .failure = Some("another diagnostic".into());
        let _ = app.update(Message::AccountUi(Action::ProbeFinished(
            late.clone().answered(
                Outcome::Answered {
                    identity: Some(Identity::default()),
                    catalog: None,
                    snapshot: Box::new(UsageSnapshot::state(
                        UsageStatus::Ok,
                        "late old executable",
                        now + 1,
                    )),
                },
                false,
            ),
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert!(!state.usage().present);
        assert_eq!(state.usage().snapshot.as_ref(), Some(&live));
        assert_eq!(state.usage().failure.as_deref(), Some("another diagnostic"));
        assert!(state.usage().identity.is_none());
        assert!(!state.schedule().in_flight(now));
        assert_eq!(state.owner, owner);
        assert!(app.probe_account(&id, Trigger::Manual, now).is_none());

        // Fresh discovery can restore presence, but never admits another owner.
        let _ = app.locate_accounts();
        finish_discovery(&mut app, BTreeMap::from([(Provider::Claude, true)]));
        assert!(app.account_ui.account(&id).unwrap().usage().present);
        let fresh = UsageSnapshot::state(UsageStatus::Ok, "fresh executable", now + 2);
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        let answer = |request: Request| {
            Message::AccountUi(Action::ProbeFinished(request.answered(
                Outcome::Answered {
                    identity: None,
                    catalog: None,
                    snapshot: Box::new(fresh.clone()),
                },
                false,
            )))
        };
        let _ = app.update(answer(late));
        assert_eq!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .as_ref(),
            Some(&live)
        );
        let _ = app.update(answer(ticket));
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.usage().present);
        assert!(state.usage().failure.is_none());
        assert_eq!(state.usage().snapshot.as_ref(), Some(&fresh));
        assert_eq!(state.owner, owner);
        assert_eq!(state.account, account);
        assert_eq!(app.account_ui.registry, registry);

        // Unknown or positive installation retains the established live-report behavior.
        for installed in [None, Some(true)] {
            let mut app = context_inspector_test_app(false);
            let id = app.account_ui.add_managed_fixture(Provider::Claude, 911);
            let recipe = recipe_on(&app, &id);
            app.account_ui.installed.remove(&Provider::Claude);
            if let Some(installed) = installed {
                app.account_ui.installed.insert(Provider::Claude, installed);
            }
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().present = false;
            state.usage_for_test().failure = Some("previous failure".into());
            state.usage_for_test().snapshot = Some(UsageSnapshot::state(
                UsageStatus::Ok,
                "previous usage",
                now - 1,
            ));
            let _ =
                app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.5), now)]);
            let state = app.account_ui.account(&id).unwrap();
            assert!(state.usage().present);
            assert!(state.usage().failure.is_none());
            assert_eq!(
                state.usage().snapshot.as_ref().unwrap().source,
                UsageSource::Live
            );
        }
    }

    #[test]
    fn live_usage_cannot_restore_an_account_whose_home_discovery_found_missing() {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 912);
        let recipe = recipe_on(&app, &id);
        let now = now_ms();
        {
            // An earlier probe read this account's usage.
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().present = true;
            let mut probed = UsageSnapshot::state(UsageStatus::Ok, "", now - 60_000);
            probed.detail = None;
            state.usage_for_test().snapshot = Some(probed);
        }
        // The CLI remains installed, but this account's home was moved aside.
        let _ = app.locate_accounts();
        let restored = app
            .account_ui
            .accounts
            .iter()
            .filter(|state| !state.account.is_brokered())
            .map(|state| Restored {
                id: state.id.clone(),
                present: state.id != id,
                entry: None,
            })
            .collect();
        let _ = app.update(Message::AccountUi(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners: app.account_ui.discovery_owners(),
            restored,
            installed: BTreeMap::from([(Provider::Claude, true)]),
        }));
        assert!(!app.account_ui.account(&id).unwrap().usage().present);

        // A conversation still running from that home keeps reporting usage.
        let _ = app.account_reported(Provider::Claude, &recipe, vec![(claude_report(0.4), now)]);
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().source,
            UsageSource::Live
        );
        assert!(
            !state.usage().present,
            "live usage does not prove the home exists"
        );

        // Only a fresh discovery that finds the home again restores it.
        let _ = app.locate_accounts();
        finish_discovery(&mut app, BTreeMap::from([(Provider::Claude, true)]));
        assert!(app.account_ui.account(&id).unwrap().usage().present);
    }

    #[test]
    fn a_failed_system_check_cannot_keep_a_missing_account_in_the_table() {
        let provider = Provider::Claude;
        let id = Account::system(provider).id();
        let mut app = context_inspector_test_app(false);
        let managed = app.account_ui.add_managed_fixture(provider, 2226);
        app.account_ui.set_cli_for_test(provider, true);
        let listed = |app: &Cagents| table::row_ids_for_test(&app.account_ui, provider);
        let fail = |ticket: Request| {
            Message::AccountUi(Action::ProbeFinished(ticket.answered(
                Outcome::Failed("The provider returned no usable quota".into()),
                false,
            )))
        };
        // The first failed check still gives the reader a row with a retry.
        let before = now_ms().saturating_sub(60_000);
        let initial = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Manual, before);
        drop(app.update(fail(initial)));
        assert!(listed(&app).contains(&id));

        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("claude-home");
        let account = Account {
            provider,
            home: account::AccountHome::SystemAt { path: home.clone() },
        };
        let discover = |app: &mut Cagents| {
            let installed = BTreeMap::from([(provider, true)]);
            let restored = restore(
                std::slice::from_ref(&account),
                None,
                now_ms(),
                &installed,
                false,
            );
            drop(app.locate_accounts());
            drop(app.update(Message::AccountUi(Action::Located {
                generation: app.account_ui.discovery_generation,
                owners: app.account_ui.discovery_owners(),
                restored,
                installed,
            })));
        };
        // A symlink loop deterministically represents a failed metadata
        // inspection even when the tests run as root.
        std::os::unix::fs::symlink("claude-home", &home).unwrap();
        discover(&mut app);
        assert!(listed(&app).contains(&id));
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .absent_since
                .is_none()
        );

        let pending = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Manual, before + 1_000);
        std::fs::remove_file(&home).unwrap();
        discover(&mut app);
        assert!(!listed(&app).contains(&id));
        drop(app.update(fail(pending)));
        assert!(!listed(&app).contains(&id));
        assert!(listed(&app).contains(&managed));

        std::fs::create_dir(&home).unwrap();
        discover(&mut app);
        assert!(listed(&app).contains(&id));

        let incomplete = BTreeMap::from([(provider, false)]);
        assert!(restore(&[account], None, now_ms(), &incomplete, true).is_empty());
        app.account_ui.installed = incomplete;
        app.account_ui.installed_provisional = true;
        assert!(listed(&app).contains(&id));
    }

    #[test]
    fn only_a_probe_started_after_discovery_can_restore_a_missing_home() {
        let mut app = context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 913);
        let answer = |ticket: Request, status| {
            Message::AccountUi(Action::ProbeFinished(ticket.answered(
                Outcome::Answered {
                    catalog: None,
                    identity: None,
                    snapshot: Box::new(UsageSnapshot::state(status, "", now_ms())),
                },
                false,
            )))
        };
        let missing = |app: &mut Cagents| {
            let _ = app.locate_accounts();
            let restored = app
                .account_ui
                .accounts
                .iter()
                .filter(|state| !state.account.is_brokered())
                .map(|state| Restored {
                    id: state.id.clone(),
                    present: state.id != id,
                    entry: None,
                })
                .collect();
            let _ = app.update(Message::AccountUi(Action::Located {
                generation: app.account_ui.discovery_generation,
                owners: app.account_ui.discovery_owners(),
                restored,
                installed: BTreeMap::from([(Provider::Claude, true)]),
            }));
        };

        // A probe already running when discovery found the home missing
        // describes the home as it was.
        let before = now_ms().saturating_sub(1_000);
        let probe = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, before);
        missing(&mut app);
        let _ = app.update(answer(probe, UsageStatus::Ok));
        assert!(!app.account_ui.account(&id).unwrap().usage().present);

        // The probe discovery starts next confirms the home is not set up.
        let after = now_ms();
        let probe = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, after);
        let _ = app.update(answer(probe, UsageStatus::Unavailable));
        assert!(!app.account_ui.account(&id).unwrap().usage().present);

        // Once the home is back, a later probe that reaches the CLI restores
        // it, and live usage can again clear a failure.
        let probe = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Focus, now_ms());
        let _ = app.update(answer(probe, UsageStatus::Ok));
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.usage().present);
        assert_eq!(state.usage().absent_since, None);
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .failure = Some("timed out".into());
        let recipe = recipe_on(&app, &id);
        let _ = app.account_reported(
            Provider::Claude,
            &recipe,
            vec![(claude_report(0.4), now_ms() + 1_000)],
        );
        assert_eq!(app.account_ui.account(&id).unwrap().usage().failure, None);
    }

    #[test]
    fn a_manual_refresh_survives_account_changes_during_its_discovery() {
        let root = tempfile::tempdir().unwrap();
        let mut app = context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let mut linked = linked_logins(
            &mut app,
            root.path(),
            &["kept@example.test", "removed@example.test"],
        );
        let (removed_key, _) = linked.pop().unwrap();
        let (_, kept) = linked.pop().unwrap();
        {
            let state = app.account_ui.account_mut(&kept).unwrap();
            state.usage_for_test().present = true;
            state.usage_for_test().snapshot =
                Some(UsageSnapshot::state(UsageStatus::Ok, "history", now_ms()));
            state.schedule_for_test().observe(now_ms());
        }
        let _ = app.update(Message::AccountUi(Action::Refresh(kept.clone())));
        let generation = app.account_ui.discovery_generation;
        let owners = app.account_ui.discovery_owners();
        // Another account's removal lands before this discovery answers.
        let mut changed = app.account_ui.registry.clone();
        changed.unregister(removed_key);
        let _ = app.update(Message::AccountUi(Action::RegistryLoaded(Ok(changed))));
        assert_ne!(owners, app.account_ui.discovery_owners());
        let _ = app.update(Message::AccountUi(Action::Located {
            generation,
            owners,
            restored: Vec::new(),
            installed: BTreeMap::from([(Provider::Codex, true)]),
        }));
        assert!(
            app.account_ui.discovery_generation > generation,
            "the outdated result asks again instead of being dropped"
        );
        assert!(app.account_ui.discovery_manual.contains_key(&kept));
        finish_discovery(&mut app, BTreeMap::from([(Provider::Codex, true)]));
        assert!(app.account_ui.discovery_manual.is_empty());
        assert!(
            app.account_ui
                .account(&kept)
                .unwrap()
                .schedule()
                .in_flight(now_ms()),
            "the retained Try again still probes the kept account"
        );
    }

    #[test]
    fn a_prepared_login_keeps_the_path_that_selected_its_program() {
        let account = Account::system(Provider::Codex);
        let old = std::ffi::OsString::from("/old/node/bin:/old/cli/bin");
        let new = std::ffi::OsString::from("/new/node/bin:/new/cli/bin");
        let prepared = login_launch_with_path(
            &account,
            Path::new("/old/cli/bin/codex"),
            "/private/home".into(),
            true,
            Some(&old),
        )
        .unwrap();
        let later = login_launch_with_path(
            &account,
            Path::new("/new/cli/bin/codex"),
            "/private/home".into(),
            true,
            Some(&new),
        )
        .unwrap();
        assert_eq!(prepared.program, "/old/cli/bin/codex");
        assert_eq!(
            prepared.environment.get("PATH").map(String::as_str),
            old.to_str()
        );
        assert_eq!(
            later.environment.get("PATH").map(String::as_str),
            new.to_str()
        );
        assert_eq!(prepared.arguments, later.arguments);
        assert_eq!(prepared.unset_environment, later.unset_environment);
    }

    async fn lifecycle_message(task: Task<Message>) -> Message {
        use cosmic::iced::futures::StreamExt;
        // The local link test runs an `agy --version` subprocess with its own
        // deadline, then waits for registry work. Leave headroom for both on a
        // busy host so this guard only catches a stuck lifecycle task.
        tokio::time::timeout(Duration::from_secs(60), async {
            let mut stream = iced::runtime::task::into_stream(task).expect("lifecycle task");
            let action = stream.next().await.expect("one completion");
            assert!(
                stream.next().await.is_none(),
                "no hidden follow-up operation"
            );
            match action {
                iced::runtime::Action::Output(cosmic::Action::App(message)) => message,
                _ => panic!("only the captured account completion is emitted"),
            }
        })
        .await
        .expect("account lifecycle task did not finish within 60 seconds")
    }

    #[tokio::test]
    async fn selected_daemon_removal_refusal_keeps_managed_history_and_linked_forget_keeps_files() {
        use std::os::unix::fs::MetadataExt;
        use std::sync::{Arc, Mutex};

        let directory = tempfile::tempdir().unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let store = Store::at(directory.path().join("registry"));
        let (key, home) = store
            .create_pending(&homes, Provider::Codex, 1, || {
                homes.create(Provider::Codex, None)
            })
            .unwrap();
        std::fs::write(home.join("history.jsonl"), b"synthetic managed history").unwrap();
        let managed = Account::managed(Provider::Codex, key, home.clone());
        let (registry, registered) = store
            .update(|registry| {
                registry.register(
                    registry::Registered {
                        key,
                        provider: Provider::Codex,
                        linked_home: None,
                        label: None,
                        email: Some("fixture@example.test".into()),
                        organization: None,
                        added_at: 1,
                    },
                    &[],
                )
            })
            .unwrap();
        registered.unwrap();
        assert!(registry.find(key).is_some());
        let linked_home = directory.path().join("linked");
        std::fs::create_dir(&linked_home).unwrap();
        std::fs::write(
            linked_home.join("history.jsonl"),
            b"synthetic linked history",
        )
        .unwrap();
        let linked_key = uuid::Uuid::new_v4();
        store
            .update(|registry| {
                registry.link(
                    Provider::Codex,
                    linked_key,
                    linked_home.clone(),
                    None,
                    Some(&homes),
                    2,
                )
            })
            .unwrap()
            .1
            .unwrap();
        store
            .update(|registry| {
                registry.set_default(&managed);
                registry.set_project_default(&directory.path().join("project"), &managed);
            })
            .unwrap();
        let linked = Account::linked(Provider::Codex, linked_key, linked_home.clone());
        let parked = home
            .parent()
            .unwrap()
            .join(format!(".removing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&parked).unwrap();
        std::fs::write(parked.join("old-history"), b"unrelated interrupted removal").unwrap();
        let original = store.load().unwrap();
        let inode = home.metadata().unwrap().ino();
        let mut app = context_inspector_test_app(false);
        app.account_ui = State::new(None, Some(store.clone()), Some(homes.clone())).into();
        app.account_ui.set_registry(original.clone());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let expected = managed.id();
        let task = app.remove_account_via(managed.id(), move |operation| {
            assert_eq!(operation, account::remote::Operation::Remove { id: expected });
            seen.lock().unwrap().push(operation);
            Err(RequestError::Failed("File deletion is not available in this build. Your account and its files were kept.".into()))
        });
        assert!(
            requests.lock().unwrap().is_empty(),
            "no synchronous local deletion"
        );
        // Changing the open account cannot retarget the captured request.
        app.account_ui.popover = Some(linked.id());
        let message = lifecycle_message(task).await;
        assert!(
            matches!(&message, Message::AccountUi(Action::Removed { id, result: Err(RequestError::Failed(reason)) }) if *id == managed.id() && reason.contains("files were kept"))
        );
        drop(app.update(message));
        assert_eq!(app.account_ui.registry, original);
        assert_eq!(store.load().unwrap(), original);
        assert!(app.account_ui.account(&managed.id()).is_some());
        assert!(app.account_ui.removing.is_empty());
        assert_eq!(home.metadata().unwrap().ino(), inode);
        assert_eq!(
            std::fs::read(home.join("history.jsonl")).unwrap(),
            b"synthetic managed history"
        );
        assert_eq!(
            std::fs::read(parked.join("old-history")).unwrap(),
            b"unrelated interrupted removal"
        );

        // A linked home still requires admission; refusal keeps metadata and files.
        let seen = requests.clone();
        let task = app.remove_account_via(linked.id(), move |operation| {
            seen.lock().unwrap().push(operation);
            Err(RequestError::Failed(
                "This home still belongs to a hosted process".into(),
            ))
        });
        drop(app.update(lifecycle_message(task).await));
        assert_eq!(app.account_ui.registry, original);
        assert_eq!(store.load().unwrap(), original);
        assert!(app.account_ui.account(&linked.id()).is_some());
        // The synthetic metadata backend models a successful reserved forget;
        // real physical-owner admission is covered by the existing HOST tests.
        let backend = store.clone();
        let seen = requests.clone();
        let expected = linked.id();
        let task = app.remove_account_via(linked.id(), move |operation| {
            assert_eq!(
                operation,
                account::remote::Operation::Remove { id: expected }
            );
            seen.lock().unwrap().push(operation);
            let (registry, removed) = backend
                .update(|registry| registry.unregister(linked_key))
                .unwrap();
            assert!(removed.is_some());
            Ok((registry, None))
        });
        let message = lifecycle_message(task).await;
        assert!(
            matches!(&message, Message::AccountUi(Action::Removed { id, result: Ok(removed) }) if *id == linked.id() && removed.1.is_none())
        );
        drop(app.update(message));
        assert!(app.account_ui.account(&linked.id()).is_none());
        assert!(app.account_ui.account(&managed.id()).is_some());
        assert_eq!(app.account_ui.registry, store.load().unwrap());
        assert_eq!(
            app.account_ui
                .registry
                .default_account(Provider::Codex, Some(&homes))
                .id(),
            managed.id()
        );
        assert_eq!(
            app.account_ui
                .registry
                .project_choice(&directory.path().join("project"), Provider::Codex),
            Some(key.to_string().as_str())
        );
        assert_eq!(
            *requests.lock().unwrap(),
            vec![
                account::remote::Operation::Remove { id: managed.id() },
                account::remote::Operation::Remove { id: linked.id() },
                account::remote::Operation::Remove { id: linked.id() },
            ]
        );
        assert_eq!(
            std::fs::read(linked_home.join("history.jsonl")).unwrap(),
            b"synthetic linked history"
        );
        assert_eq!(
            std::fs::read(home.join("history.jsonl")).unwrap(),
            b"synthetic managed history"
        );
        assert_eq!(
            std::fs::read(parked.join("old-history")).unwrap(),
            b"unrelated interrupted removal"
        );
        assert!(
            iced::runtime::task::into_stream(app.remove_account_via(linked.id(), |_| panic!(
                "missing row cannot issue another request"
            )))
            .is_none()
        );
    }

    #[tokio::test]
    async fn pending_abandon_keeps_original_key_home_and_unrelated_parked_history() {
        use std::os::unix::fs::MetadataExt;
        use std::sync::{Arc, Mutex};

        let directory = tempfile::tempdir().unwrap();
        let homes = Homes::at(directory.path().join("accounts"));
        let store = Store::at(directory.path().join("registry"));
        let (key, home) = store
            .create_pending(&homes, Provider::Codex, 1, || {
                homes.create(Provider::Codex, None)
            })
            .unwrap();
        std::fs::write(home.join("history.jsonl"), b"synthetic pending history").unwrap();
        let parked = home
            .parent()
            .unwrap()
            .join(format!(".removing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&parked).unwrap();
        std::fs::write(
            parked.join("old-history"),
            b"keep original removal evidence",
        )
        .unwrap();
        let original = store.load().unwrap();
        let inode = home.metadata().unwrap().ino();
        let mut app = context_inspector_test_app(false);
        app.account_ui = State::new(None, Some(store.clone()), Some(homes.clone())).into();
        app.account_ui.set_registry(original.clone());
        app.account_ui.logins.push(Login {
            provider: Provider::Codex,
            key,
            home: home.clone(),
            phase: LoginPhase::Settling,
            attempts: 1,
            next_check: 0,
            started_at: 1,
            recovered: false,
            after_busy: false,
            duplicate_of: None,
            refusal_noticed: false,
            discard_failures: 0,
            discard_cancelled_code: false,
        });
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let task = app.discard_home_via(key, Provider::Codex, move |operation| {
            seen.lock().unwrap().push(operation);
            Err(RequestError::Failed(
                "Synthetic lost reply; outcome unconfirmed".into(),
            ))
        });
        let message = lifecycle_message(task).await;
        assert!(
            matches!(&message, Message::AccountUi(Action::LoginSettled { key: received, result: Err(_) }) if *received == key)
        );
        // As `check_logins` does before sending a discard.
        app.account_ui.logins[0].phase = LoginPhase::Discarding;
        drop(app.update(message));
        assert_eq!(store.load().unwrap(), original);
        assert_eq!(app.account_ui.logins.len(), 1);
        assert_eq!(app.account_ui.logins[0].key, key);
        assert_eq!(app.account_ui.logins[0].phase, LoginPhase::DiscardWaiting);
        let seen = requests.clone();
        let task = app.discard_home_via(key, Provider::Codex, move |operation| {
            seen.lock().unwrap().push(operation);
            Ok(Settled::Duplicate {
                existing: Account::system(Provider::Codex).id(),
                registry: None,
            })
        });
        let message = lifecycle_message(task).await;
        assert!(
            matches!(&message, Message::AccountUi(Action::LoginSettled { key: received, result: Err(_) }) if *received == key)
        );
        // As `check_logins` does before sending a discard.
        app.account_ui.logins[0].phase = LoginPhase::Discarding;
        drop(app.update(message));
        assert_eq!(store.load().unwrap(), original);
        assert_eq!(app.account_ui.logins[0].key, key);
        let seen = requests.clone();
        let task = app.discard_home_via(key, Provider::Codex, move |operation| {
            seen.lock().unwrap().push(operation);
            Ok(Settled::Abandoned(None))
        });
        let message = lifecycle_message(task).await;
        assert!(
            matches!(&message, Message::AccountUi(Action::LoginSettled { key: received, result: Err(_) }) if *received == key)
        );
        // As `check_logins` does before sending a discard. This test walks
        // through every kind of unconfirmed reply, more than one sign-in's
        // discards allow; that bound is tested on its own.
        app.account_ui.logins[0].phase = LoginPhase::Discarding;
        app.account_ui.logins[0].discard_failures = 0;
        drop(app.update(message));
        assert_eq!(store.load().unwrap(), original);
        assert_eq!(app.account_ui.logins[0].key, key);
        let backend = store.clone();
        let seen = requests.clone();
        let task = app.discard_home_via(key, Provider::Codex, move |operation| {
            assert_eq!(
                operation,
                account::remote::Operation::Abandon {
                    provider: Provider::Codex,
                    key
                }
            );
            seen.lock().unwrap().push(operation);
            let (registry, ()) = backend.update(|registry| registry.abandon(key)).unwrap();
            Ok(Settled::Abandoned(Some(registry)))
        });
        let message = lifecycle_message(task).await;
        assert!(
            matches!(&message, Message::AccountUi(Action::LoginSettled { key: received, result: Ok(settled) }) if *received == key && matches!(**settled, Settled::Abandoned(Some(_))))
        );
        // As `check_logins` does before sending a discard.
        app.account_ui.logins[0].phase = LoginPhase::Discarding;
        drop(app.update(message));
        assert!(app.account_ui.logins.is_empty());
        assert_eq!(app.account_ui.registry, store.load().unwrap());
        assert!(app.account_ui.registry.pending().is_empty());
        assert_eq!(home.metadata().unwrap().ino(), inode);
        assert_eq!(
            std::fs::read(home.join("history.jsonl")).unwrap(),
            b"synthetic pending history"
        );
        assert_eq!(
            std::fs::read(parked.join("old-history")).unwrap(),
            b"keep original removal evidence"
        );
        assert_eq!(
            *requests.lock().unwrap(),
            vec![
                account::remote::Operation::Abandon {
                    provider: Provider::Codex,
                    key
                };
                4
            ]
        );
        // Already-settled/unknown metadata is not a fresh operation or a cleanup permit.
        assert!(
            abandon_home(Provider::Codex, key, |_| Err(RequestError::Failed(
                "The pending sign-in changed on the device".into()
            )))
            .is_err()
        );
        assert_eq!(
            std::fs::read(parked.join("old-history")).unwrap(),
            b"keep original removal evidence"
        );
    }
    #[test]
    fn limit_refresh_waits_for_an_older_probe_and_preserves_policy_owner_and_login_fences() {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms();
        let known_login = Identity {
            email: Some("fixture-old@example.invalid".into()),
            ..Identity::default()
        };
        app.refresh_ui.focused = true;
        app.account_ui.registry_ready = false;
        drop(app.account_limit_reported(Provider::Codex, &recipe));
        assert!(app.account_ui.pending_probe_for_test(&id).is_none());
        assert_eq!(
            app.account_ui.account(&id).unwrap().queued,
            Some(Trigger::Limit)
        );
        app.account_ui.registry_ready = true;
        let old = app.account_ui.begin_probe_for_test(&id, Trigger::Tick, now);
        drop(app.account_limit_reported(Provider::Codex, &recipe));
        drop(app.account_limit_reported(Provider::Codex, &recipe));
        assert!(
            app.account_ui
                .pending_probe_for_test(&id)
                .unwrap()
                .same(&old)
        );
        assert_eq!(
            app.account_ui.account(&id).unwrap().queued,
            Some(Trigger::Limit)
        );
        drop(app.account_probed(old.clone().answered(
            Outcome::Answered {
                identity: Some(known_login.clone()),
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::Ok,
                    "old cached answer",
                    now,
                )),
            },
            false,
        )));
        let fresh = app.account_ui.pending_probe_for_test(&id).unwrap();
        assert!(!fresh.same(&old));
        assert!(
            fresh.force(),
            "an older cached result cannot satisfy the new rejection"
        );
        assert!(app.account_ui.account(&id).unwrap().queued.is_none());
        // A limit probe admitted under one login cannot replace another login's state.
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().identity = Some(Identity {
            organization: Some("fixture-login-changed-during-read".into()),
            ..Identity::default()
        });
        drop(app.account_probed(fresh.answered(
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::Limited,
                    "changed login result",
                    now + 1,
                )),
            },
            false,
        )));
        assert!(app.account_ui.pending_probe_for_test(&id).is_none());
        assert_eq!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .as_ref()
                .unwrap()
                .detail
                .as_deref(),
            Some("old cached answer")
        );
        // A queued event from one login cannot force a read for its replacement.
        let state = app.account_ui.account_mut(&id).unwrap();
        state.probe.abandon();
        state.queued = Some(Trigger::Limit);
        state.limit_refresh_identity = Some(Some(known_login));
        state.usage_for_test().identity = Some(Identity {
            organization: Some("fixture-new-login".into()),
            ..Identity::default()
        });
        drop(app.probe_queued(Provider::Codex));
        assert!(app.account_ui.pending_probe_for_test(&id).is_none());
        assert!(app.account_ui.account(&id).unwrap().queued.is_none());
    }
    #[test]
    fn plan_refreshes_keep_queued_and_in_flight_limit_probes() {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms();
        app.refresh_ui.focused = true;
        app.account_ui.registry_ready = true;
        let mut identity = Identity {
            email: Some("fixture@example.test".into()),
            organization: Some("fixture-org".into()),
            ..Identity::default()
        };
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .identity = Some(identity.clone());
        let older = app.account_ui.begin_probe_for_test(&id, Trigger::Tick, now);
        drop(app.account_limit_reported(Provider::Codex, &recipe));
        assert_eq!(
            app.account_ui.account(&id).unwrap().queued,
            Some(Trigger::Limit)
        );

        identity.plan = Some("plus".into());
        drop(app.account_probed(older.answered(
            Outcome::Answered {
                identity: Some(identity.clone()),
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(UsageStatus::Ok, "older probe", now)),
            },
            false,
        )));
        let limit = app
            .account_ui
            .pending_probe_for_test(&id)
            .expect("queued limit probe");
        assert!(limit.force());
        identity.plan = Some("pro".into());
        app.account_ui
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .identity = Some(identity.clone());
        drop(app.account_probed(limit.answered(
            Outcome::Answered {
                identity: Some(identity),
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::Limited,
                    "forced limit probe",
                    now + 1,
                )),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().detail.as_deref(),
            Some("forced limit probe")
        );
        assert!(state.probe.pending_for_test().is_none() && state.queued.is_none());
    }
    #[test]
    fn a_live_denial_can_trigger_failover_while_the_new_plan_is_being_verified() {
        let mut app = context_inspector_test_app(false);
        let account = Account::system(Provider::Codex);
        let id = account.id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms();
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().snapshot = Some(UsageSnapshot {
            plan: Some("plus".into()),
            ..UsageSnapshot::state(UsageStatus::Ok, "", now - 1)
        });
        let limits = account::codex::parse_update(&serde_json::json!({"rateLimits": {
            "primary": {"usedPercent": 100, "windowDurationMins": 300},
            "planType": "pro",
            "rateLimitReachedType": "primary"
        }}))
        .unwrap();
        drop(app.account_reported(
            Provider::Codex,
            &recipe,
            vec![(LiveReport::CodexLimits(limits), now)],
        ));
        assert!(
            app.account_ui
                .account(&id)
                .unwrap()
                .probe
                .usage_invalidated(now)
        );
        assert!(app.account_ui.routing_blocked(&account, now));
    }

    #[test]
    fn live_codex_plan_changes_can_keep_verified_in_flight_inventory() {
        let email = "fixture@example.test";
        for (reply_email, reply_plan, status, live_plan, signed_out, merged) in [
            (email, "pro", UsageStatus::Ok, None, false, true),
            (
                "other@example.test",
                "pro",
                UsageStatus::Ok,
                None,
                false,
                false,
            ),
            (email, "plus", UsageStatus::Ok, None, false, false),
            (email, "pro", UsageStatus::NeedsLogin, None, false, false),
            (email, "pro", UsageStatus::Ok, Some("team"), false, false),
            (email, "pro", UsageStatus::Ok, None, true, false),
        ] {
            let mut app = context_inspector_test_app(false);
            let id = Account::system(Provider::Codex).id();
            let recipe = recipe_on(&app, &id);
            let now = now_ms();
            app.refresh_ui.focused = true;
            app.account_ui.registry_ready = true;
            let state = app.account_ui.account_mut(&id).unwrap();
            let identity = Identity {
                email: Some(email.into()),
                plan: Some("plus".into()),
                ..Identity::default()
            };
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "previous", now);
            snapshot.plan = identity.plan.clone();
            snapshot.codex_plan_observed_at = Some(now);
            state.usage_for_test().identity = Some(identity.clone());
            state.usage_for_test().snapshot = Some(snapshot);
            state.probe.set_inventory_time_for_test(now);
            let ticket = app
                .account_ui
                .begin_probe_for_test(&id, Trigger::Limit, now);
            let login = |chatgpt, plan: Option<&str>| {
                LiveReport::CodexLogin(account::codex::LoginUpdate {
                    chatgpt,
                    plan: plan.map(str::to_owned),
                })
            };
            drop(app.account_reported(
                Provider::Codex,
                &recipe,
                vec![(login(true, Some("pro")), now + 1)],
            ));
            let limits = account::codex::parse_update(&serde_json::json!({"rateLimits": {
                "primary": {"usedPercent": 100, "windowDurationMins": 300},
                "planType": live_plan,
                "rateLimitReachedType": "primary"
            }}))
            .unwrap();
            drop(app.account_reported(
                Provider::Codex,
                &recipe,
                vec![(LiveReport::CodexLimits(limits), now + 3)],
            ));
            if signed_out {
                drop(app.account_reported(
                    Provider::Codex,
                    &recipe,
                    vec![(login(false, None), now + 4)],
                ));
            }
            let state = app.account_ui.account(&id).unwrap();
            assert!(state.probe.inventory_invalidated_for_test());
            let mut full = UsageSnapshot::state(status, "forced", now + 2);
            if status == UsageStatus::Ok {
                full.plan = Some("pro".into());
                full.codex_plan_observed_at = Some(now + 2);
            }
            drop(app.account_probed(ticket.answered(
                Outcome::Answered {
                    identity: Some(Identity {
                        email: Some(reply_email.into()),
                        plan: Some(reply_plan.into()),
                        ..identity
                    }),
                    catalog: None,
                    snapshot: Box::new(full),
                },
                false,
            )));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state.probe.inventory_observed_at(),
                merged.then_some(now + 2)
            );
            assert_eq!(state.probe.inventory_invalidated_for_test(), !merged);
            let snapshot = state.usage().snapshot.as_ref().unwrap();
            assert_eq!(snapshot.windows[0].used, 1.0);
            assert_eq!(
                snapshot.plan.as_deref(),
                Some(if merged {
                    "pro"
                } else {
                    live_plan.unwrap_or("plus")
                })
            );
        }
    }

    #[test]
    fn live_codex_plan_changes_keep_verification_due_after_an_older_sparse_reply() {
        for (latest_plan, newer_neutral_login) in [("team", true), ("plus", false)] {
            let mut app = context_inspector_test_app(false);
            let id = Account::system(Provider::Codex).id();
            let recipe = recipe_on(&app, &id);
            let now = now_ms() - 100;
            app.refresh_ui.focused = true;
            app.account_ui.registry_ready = true;
            let identity = Identity {
                email: Some("fixture@example.test".into()),
                plan: Some("plus".into()),
                ..Identity::default()
            };
            let reading = |plan, used, observed_at| {
                account::codex::parse_rate_limits(
                    &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {
                        "planType": plan, "primary": {"usedPercent": used},
                    }}),
                    observed_at,
                )
            };
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().identity = Some(identity.clone());
            state.usage_for_test().snapshot = Some(reading("plus", 10, now));
            state.probe.set_inventory_time_for_test(now);
            let ticket = app
                .account_ui
                .begin_probe_for_test(&id, Trigger::Limit, now);
            let login = || {
                LiveReport::CodexLogin(account::codex::parse_login_update(
                    &serde_json::json!({"authMode": "chatgpt", "planType": "pro"}),
                ))
            };
            drop(app.account_reported(Provider::Codex, &recipe, vec![(login(), now + 1)]));
            if newer_neutral_login {
                let neutral = LiveReport::CodexLogin(account::codex::LoginUpdate {
                    chatgpt: true,
                    plan: None,
                });
                drop(app.account_reported(Provider::Codex, &recipe, vec![(neutral, now + 5)]));
            }
            let limits = account::codex::parse_update(&serde_json::json!({"rateLimits": {
                "planType": latest_plan, "primary": {"usedPercent": 30},
            }}))
            .unwrap();
            drop(app.account_reported(
                Provider::Codex,
                &recipe,
                vec![(LiveReport::CodexLimits(limits), now + 4)],
            ));
            drop(app.account_reported(Provider::Codex, &recipe, vec![(login(), now + 3)]));
            let state = app.account_ui.account(&id).unwrap();
            assert_eq!(
                state
                    .probe
                    .expected_codex_plan_for_test()
                    .map(|(plan, _)| plan),
                Some(latest_plan)
            );
            assert_eq!(state.usage().snapshot.as_ref().unwrap().observed_at, now);
            assert_eq!(
                state
                    .usage()
                    .snapshot
                    .as_ref()
                    .unwrap()
                    .codex_plan_observed_at,
                Some(now + 4)
            );
            drop(app.account_probed(ticket.clone().answered(
                Outcome::Answered {
                    identity: Some(Identity {
                        plan: Some("pro".into()),
                        ..identity
                    }),
                    catalog: None,
                    snapshot: Box::new(reading("pro", 20, now + 2)),
                },
                false,
            )));
            let state = app.account_ui.account(&id).unwrap();
            let snapshot = state.usage().snapshot.as_ref().unwrap();
            assert_eq!(snapshot.plan.as_deref(), Some(latest_plan));
            assert_eq!(snapshot.codex_plan_observed_at, Some(now + 4));
            assert_eq!(snapshot.observed_at, now + 2);
            assert!(state.probe.inventory_observed_at().is_none());
            assert!(state.probe.inventory_invalidated_for_test());
            let next = state.probe.pending_for_test().unwrap();
            assert!(next.force());
            assert!(!next.same(&ticket));
        }
    }

    #[test]
    fn a_newer_planless_codex_login_does_not_mask_a_named_plan() {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms() - 100;
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().identity = Some(Identity {
            email: Some("fixture@example.test".into()),
            plan: Some("plus".into()),
            ..Identity::default()
        });
        state.usage_for_test().snapshot = Some(account::codex::parse_rate_limits(
            &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {"planType": "plus"}}),
            now + 10,
        ));
        state.probe.set_inventory_time_for_test(now + 10);
        app.account_ui
            .begin_probe_for_test(&id, Trigger::Limit, now + 10);
        let login = |chatgpt, plan: Option<&str>| {
            LiveReport::CodexLogin(account::codex::LoginUpdate {
                chatgpt,
                plan: plan.map(str::to_owned),
            })
        };
        drop(app.account_reported(
            Provider::Codex,
            &recipe,
            vec![
                (login(true, None), now + 40),
                (login(true, Some("team")), now + 30),
                (login(false, None), now + 35),
                (login(true, Some("plus")), now + 20),
            ],
        ));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.expected_codex_plan_for_test(),
            Some(("team", now + 30))
        );
        assert_eq!(
            state.probe.codex_auth_mode_for_test(),
            Some((now + 40, true))
        );
        assert!(state.probe.inventory_invalidated_for_test());
    }

    #[test]
    fn a_limits_only_codex_probe_cannot_replace_plan_evidence_across_logins() {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let now = now_ms() - 100;
        let reading = |plan, observed_at| {
            account::codex::parse_rate_limits(
                &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {"planType": plan}}),
                observed_at,
            )
        };
        let identity = |email: &str| Identity {
            email: Some(email.into()),
            ..Identity::default()
        };
        let mut reply = |at, identity, snapshot| {
            let ticket = app
                .account_ui
                .begin_probe_for_test(&id, Trigger::Manual, at);
            drop(app.account_probed(ticket.answered(
                Outcome::Answered {
                    identity,
                    catalog: None,
                    snapshot: Box::new(snapshot),
                },
                false,
            )));
            let state = app.account_ui.account(&id).unwrap();
            (
                state.usage().identity.clone(),
                state.usage().snapshot.clone().unwrap(),
                state.probe.inventory_observed_at(),
            )
        };
        let first = identity("first@example.test");
        let second = identity("second@example.test");
        let mut team = reading("team", now + 10);
        team.codex_plan_observed_at = Some(now + 40);
        let ambiguous = reading("plus", now + 30);
        let switched = reading("pro", now + 35);

        // A provider that previously reported no usage can start reporting
        // limits. A verified reading then supplies the account even when
        // its independent quota clock is older.
        reply(
            now,
            None,
            UsageSnapshot::state(UsageStatus::Unavailable, "", now),
        );
        assert_eq!(reply(now, None, ambiguous.clone()).1, ambiguous);
        assert_eq!(reply(now, Some(first.clone()), team.clone()).1, team);
        assert_eq!(
            reply(now, None, ambiguous),
            (Some(first), team, Some(now + 10)),
        );
        assert_eq!(
            reply(now, Some(second.clone()), switched.clone()).1,
            switched
        );
        assert_eq!(
            reply(now, None, reading("team", now + 45)),
            (Some(second), switched, Some(now + 35)),
        );
    }

    #[test]
    fn verified_codex_probes_restore_auth_mode_after_a_sign_out_notification() {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms() - 100;
        let identity = Identity {
            email: Some("fixture@example.test".into()),
            plan: Some("plus".into()),
            ..Identity::default()
        };
        let reading = |at| UsageSnapshot {
            plan: identity.plan.clone(),
            codex_partial_observations: Default::default(),
            codex_plan_observed_at: Some(at),
            ..UsageSnapshot::state(UsageStatus::Ok, "", at)
        };
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().identity = Some(identity.clone());
        state.usage_for_test().snapshot = Some(reading(now + 10));
        state.probe.set_inventory_time_for_test(now + 10);
        let stale = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Manual, now + 10);
        let signed_out = || {
            LiveReport::CodexLogin(account::codex::LoginUpdate {
                chatgpt: false,
                plan: None,
            })
        };
        drop(app.account_reported(Provider::Codex, &recipe, vec![(signed_out(), now + 20)]));
        let mut straddled = reading(now + 15);
        straddled.codex_plan_observed_at = Some(now + 25);
        drop(app.account_probed(stale.answered(
            Outcome::Answered {
                identity: Some(identity.clone()),
                catalog: None,
                snapshot: Box::new(straddled),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().observed_at,
            now + 10
        );
        assert!(state.probe.inventory_invalidated_for_test());
        let limits = account::codex::parse_update(&serde_json::json!({
            "rateLimits": {"rateLimitReachedType": "primary"}
        }))
        .unwrap();
        drop(app.account_reported(
            Provider::Codex,
            &recipe,
            vec![(LiveReport::CodexLimits(limits), now + 35)],
        ));
        let fresh = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Manual, now + 30);
        drop(app.account_probed(fresh.answered(
            Outcome::Answered {
                identity: Some(identity.clone()),
                catalog: None,
                snapshot: Box::new(reading(now + 30)),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.codex_auth_mode_for_test(),
            Some((now + 30, true))
        );
        assert_eq!(
            state.usage().snapshot.as_ref().unwrap().observed_at,
            now + 35
        );
        assert!(!state.probe.inventory_invalidated_for_test());
        drop(app.account_reported(Provider::Codex, &recipe, vec![(signed_out(), now + 40)]));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.codex_login_changed_at_for_test(),
            Some(now + 40)
        );
        assert!(state.probe.inventory_invalidated_for_test());
    }

    #[test]
    fn an_unavailable_codex_probe_cannot_order_a_login_notification() {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms() - 100;
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Manual, now);
        drop(app.account_probed(ticket.answered(
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(UsageStatus::Unavailable, "", now + 30)),
            },
            false,
        )));
        let login = LiveReport::CodexLogin(account::codex::LoginUpdate {
            chatgpt: true,
            plan: None,
        });
        drop(app.account_reported(Provider::Codex, &recipe, vec![(login, now + 20)]));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.codex_auth_mode_for_test(),
            Some((now + 20, true))
        );
        assert!(state.probe.inventory_invalidated_for_test());
    }

    #[test]
    fn delayed_codex_notifications_from_another_conversation_keep_the_latest_expectation() {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let other_recipe = LaunchRecipe {
            working_directory: recipe.working_directory.join("other-conversation"),
            ..recipe.clone()
        };
        let now = now_ms() - 100;
        let identity = Identity {
            email: Some("fixture@example.test".into()),
            plan: Some("plus".into()),
            ..Identity::default()
        };
        let reading = |plan, observed_at| {
            account::codex::parse_rate_limits(
                &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {"planType": plan}}),
                observed_at,
            )
        };
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().identity = Some(identity.clone());
        state.usage_for_test().snapshot = Some(reading("plus", now));
        let ticket = app
            .account_ui
            .begin_probe_for_test(&id, Trigger::Limit, now);
        let login = |auth, plan| {
            LiveReport::CodexLogin(account::codex::parse_login_update(
                &serde_json::json!({"authMode": auth, "planType": plan}),
            ))
        };
        drop(app.account_reported(
            Provider::Codex,
            &recipe,
            vec![(login("chatgpt", Some("pro")), now + 3)],
        ));
        let delayed_limits =
            account::codex::parse_update(&serde_json::json!({"rateLimits": {"planType": "team"}}))
                .unwrap();
        drop(app.account_reported(
            Provider::Codex,
            &other_recipe,
            vec![
                (login("chatgpt", Some("plus")), now + 1),
                (login("apiKey", None), now + 2),
                (LiveReport::CodexLimits(delayed_limits), now + 2),
            ],
        ));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.codex_auth_mode_for_test(),
            Some((now + 3, true))
        );
        assert_eq!(state.probe.expected_codex_plan_for_test().unwrap().0, "pro");
        drop(app.account_probed(ticket.answered(
            Outcome::Answered {
                identity: Some(Identity {
                    plan: Some("pro".into()),
                    ..identity
                }),
                catalog: None,
                snapshot: Box::new(reading("pro", now + 4)),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(
            state.probe.codex_auth_mode_for_test(),
            Some((now + 4, true))
        );
        assert_eq!(state.probe.inventory_observed_at(), Some(now + 4));
        assert!(!state.probe.inventory_invalidated_for_test());
    }

    #[test]
    fn delayed_codex_plans_cannot_cross_a_verified_login_change() {
        for signed_in in [true, false] {
            let mut app = context_inspector_test_app(false);
            let id = Account::system(Provider::Codex).id();
            let recipe = recipe_on(&app, &id);
            let now = now_ms() - 100;
            let state = app.account_ui.account_mut(&id).unwrap();
            state.usage_for_test().identity = Some(Identity {
                email: Some("previous@example.test".into()),
                plan: Some("plus".into()),
                ..Identity::default()
            });
            state.usage_for_test().snapshot = Some(account::codex::parse_rate_limits(
                &serde_json::json!({"ordinaryUsageAllowed": true, "rateLimits": {"planType": "plus"}}),
                now,
            ));
            let ticket = app
                .account_ui
                .begin_probe_for_test(&id, Trigger::Manual, now);
            let status = if signed_in {
                UsageStatus::Ok
            } else {
                UsageStatus::NeedsLogin
            };
            drop(app.account_probed(ticket.answered(
                Outcome::Answered {
                    identity: signed_in.then(|| Identity {
                        email: Some("current@example.test".into()),
                        ..Identity::default()
                    }),
                    catalog: None,
                    snapshot: Box::new(UsageSnapshot::state(status, "fixture", now + 2)),
                },
                false,
            )));
            let limits = account::codex::parse_update(
                &serde_json::json!({"rateLimits": {"planType": "team"}}),
            )
            .unwrap();
            drop(app.account_reported(
                Provider::Codex,
                &recipe,
                vec![
                    (LiveReport::CodexLimits(limits), now + 1),
                    (
                        LiveReport::CodexLogin(account::codex::LoginUpdate {
                            chatgpt: true,
                            plan: Some("team".into()),
                        }),
                        now + 1,
                    ),
                ],
            ));
            let state = app.account_ui.account(&id).unwrap();
            let snapshot = state.usage().snapshot.as_ref().unwrap();
            assert_eq!(snapshot.status, status);
            assert!(snapshot.plan.is_none());
            assert_eq!(state.probe.inventory_observed_at(), Some(now + 2));
            assert!(!state.probe.inventory_invalidated_for_test());
        }
    }

    #[test]
    fn a_limit_intent_survives_unknown_policy_and_deadline_wakes_are_owned_and_coalesced() {
        let mut app = context_inspector_test_app(false);
        let id = Account::system(Provider::Codex).id();
        let recipe = recipe_on(&app, &id);
        let now = now_ms();
        app.refresh_ui.focused = true;
        app.settings.show_status_bar = false;
        app.account_ui.registry_ready = false;
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().snapshot = Some(UsageSnapshot::state(
            UsageStatus::Ok,
            "recent cached zero",
            now,
        ));
        state.schedule_for_test().observe(now);
        drop(app.account_limit_reported(Provider::Codex, &recipe));
        assert!(app.account_ui.pending_probe_for_test(&id).is_none());
        assert_eq!(
            app.account_ui.account(&id).unwrap().queued,
            Some(Trigger::Limit)
        );
        app.account_ui.registry_ready = true;
        drop(app.probe_accounts(Trigger::Focus));
        assert!(app.account_ui.pending_probe_is_forced_for_test(&id));
        let state = app.account_ui.account_mut(&id).unwrap();
        state.probe.settle_for_test(now);
        drop(app.account_limit_reported(Provider::Codex, &recipe));
        let wake = app
            .account_ui
            .account(&id)
            .unwrap()
            .limit_wake
            .expect("throttle gets one exact deadline wake");
        drop(app.account_limit_reported(Provider::Codex, &recipe));
        assert_eq!(app.account_ui.account(&id).unwrap().limit_wake, Some(wake));
        let owner = app.account_ui.account(&id).unwrap().owner;
        drop(app.update_account_ui(Action::LimitReady {
            id: id.clone(),
            owner: owner + 1,
            generation: wake.0,
        }));
        assert_eq!(app.account_ui.account(&id).unwrap().limit_wake, Some(wake));
        // Move the scheduling clock past its throttle without sleeping or
        // polling the returned network/timer futures.
        let state = app.account_ui.account_mut(&id).unwrap();
        state
            .schedule_for_test()
            .start(Trigger::Limit, now - schedule::LIMIT_DEBOUNCE);
        state.schedule_for_test().succeed(now);
        drop(app.update_account_ui(Action::LimitReady {
            id: id.clone(),
            owner,
            generation: wake.0,
        }));
        let ticket = app.account_ui.pending_probe_for_test(&id).unwrap();
        assert!(ticket.force());
        assert!(app.account_ui.account(&id).unwrap().limit_wake.is_none());
        drop(app.update_account_ui(Action::LimitReady {
            id: id.clone(),
            owner,
            generation: wake.0,
        }));
        assert!(
            app.account_ui
                .pending_probe_for_test(&id)
                .unwrap()
                .same(&ticket)
        );
    }
    #[test]
    fn a_blocked_queued_limit_does_not_starve_another_account_when_usage_views_are_closed() {
        let mut app = context_inspector_test_app(false);
        let blocked = Account::system(Provider::Codex).id();
        let eligible = app.account_ui.add_managed_fixture(Provider::Codex, 881201);
        let running = app.account_ui.add_managed_fixture(Provider::Codex, 881202);
        app.refresh_ui.focused = true;
        app.settings.show_status_bar = false;
        for provider in Account::PROVIDERS {
            app.account_ui
                .registry
                .set_default(&Account::system(provider));
        }
        assert!(!app.accounts_surface_visible());
        let now = now_ms();
        let state = app.account_ui.account_mut(&blocked).unwrap();
        state.schedule_for_test().start(Trigger::Limit, now);
        state.schedule_for_test().succeed(now);
        state.queued = Some(Trigger::Limit);
        state.limit_refresh_identity = Some(state.usage().identity.clone());
        let state = app.account_ui.account_mut(&eligible).unwrap();
        state.queued = Some(Trigger::Limit);
        state.limit_refresh_identity = Some(state.usage().identity.clone());
        let old = app
            .account_ui
            .begin_probe_for_test(&running, Trigger::Tick, now);
        drop(app.account_probed(old.answered(
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(UsageStatus::Ok, "finished", now)),
            },
            false,
        )));
        assert!(
            app.account_ui
                .account(&blocked)
                .unwrap()
                .limit_wake
                .is_some(),
            "first row owns its throttle deadline"
        );
        assert!(app.account_ui.pending_probe_for_test(&blocked).is_none());
        assert!(
            app.account_ui.pending_probe_is_forced_for_test(&eligible),
            "eligible next row starts without any account-view tick"
        );
        assert_eq!(
            app.account_ui
                .of(Provider::Codex)
                .filter(|state| state.schedule().in_flight(now_ms()))
                .count(),
            1
        );
    }
    #[test]
    fn profile_plan_name_preserves_reported_text_and_discloses_raw_tier_in_tooltip() {
        let mut state = AccountState::new(Account::system(Provider::Claude));
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now_ms());
        snapshot.plan = Some("max".into());
        snapshot.plan_display_name = Some("mAX / EDU · Preview!".into());
        snapshot.rate_limit_tier = Some("default_claude_ultra_17x".into());
        state.usage_for_test().snapshot = Some(snapshot);
        assert_eq!(state.plan().as_deref(), Some("mAX / EDU · Preview!"));
        assert_eq!(
            state.plan_tooltip().map(|tip| tip.plain()).as_deref(),
            Some("Plan: mAX / EDU · Preview!\nReported rate-limit tier: default_claude_ultra_17x")
        );
        state
            .usage_for_test()
            .snapshot
            .as_mut()
            .unwrap()
            .plan_display_name = None;
        assert_eq!(state.plan().as_deref(), Some("Max"));
        assert_eq!(
            state.plan_tooltip().map(|tip| tip.plain()).as_deref(),
            Some("Plan: Max\nReported rate-limit tier: default_claude_ultra_17x")
        );
        state.usage_for_test().snapshot.as_mut().unwrap().plan = None;
        state.usage_for_test().identity = Some(Identity {
            plan: Some("pro".into()),
            ..Identity::default()
        });
        assert_eq!(state.plan().as_deref(), Some("Pro"));
        state
            .usage_for_test()
            .snapshot
            .as_mut()
            .unwrap()
            .plan_display_name = Some("   ".into());
        assert_eq!(state.plan().as_deref(), Some("Pro"));
    }

    #[test]
    fn profile_plan_badges_share_matching_family_tiers_without_duplicating_suffixes() {
        let mut state = AccountState::new(Account::system(Provider::Claude));
        for (subscription, display, tier, expected) in [
            ("max", Some("Max"), "default_claude_max_5x", "Max 5x"),
            ("max", Some("Max"), "default_claude_max_20x", "Max 20x"),
            ("max", Some("Ultra"), "default_claude_max_20x", "Ultra"),
            ("max", Some("Max 20x"), "default_claude_max_20x", "Max 20x"),
            ("max", Some("Max 20x"), "default_claude_max_5x", "Max 20x"),
            (
                "future_subscription",
                Some("qUANTUM"),
                "default_claude_quantum_7x",
                "qUANTUM 7x",
            ),
            (
                "future_subscription",
                Some("qUANTUM 7x"),
                "default_claude_quantum_7x",
                "qUANTUM 7x",
            ),
            ("max", None, "default_claude_max_20x", "Max 20x"),
        ] {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now_ms());
            snapshot.plan = Some(subscription.into());
            snapshot.plan_display_name = display.map(str::to_owned);
            snapshot.rate_limit_tier = Some(tier.into());
            state.usage_for_test().snapshot = Some(snapshot);
            assert_eq!(
                state.plan().as_deref(),
                Some(expected),
                "{display:?} with {tier}"
            );
            assert_eq!(
                state.plan_tooltip().map(|tip| tip.plain()),
                Some(format!(
                    "Plan: {expected}\nReported rate-limit tier: {tier}"
                ))
            );
        }
    }

    #[test]
    fn non_claude_plan_badges_keep_legacy_labels_without_claude_tier_rules() {
        for (provider, subscription, expected) in [
            (Provider::Codex, "plus", "Plus"),
            (Provider::Omp, "pro", "Pro"),
        ] {
            let mut state = AccountState::new(Account::system(provider));
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now_ms());
            snapshot.plan = Some(subscription.into());
            snapshot.plan_display_name = Some("Max".into());
            snapshot.rate_limit_tier = Some("default_claude_max_20x".into());
            state.usage_for_test().snapshot = Some(snapshot);
            assert_eq!(state.plan().as_deref(), Some(expected));
        }
    }

    #[test]
    fn claude_sign_in_plan_invalidation_covers_system_managed_and_only_its_generation_can_complete_it()
     {
        for managed in [false, true] {
            let mut app = context_inspector_test_app(false);
            let id = if managed {
                app.account_ui.add_managed_fixture(Provider::Claude, 919211)
            } else {
                Account::system(Provider::Claude).id()
            };
            let now = now_ms();
            let state = app.account_ui.account_mut(&id).unwrap();
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
            snapshot.plan = Some("max".into());
            snapshot.plan_display_name = Some("Old display".into());
            snapshot.rate_limit_tier = Some("old-tier".into());
            state.usage_for_test().snapshot = Some(snapshot);
            state.begin_sign_in(now);
            assert!(state.probe.profile_pending());
            assert!(
                state.plan().is_none(),
                "sign-in must not fall back to an old profile-derived label"
            );
            assert!(
                state
                    .usage()
                    .snapshot
                    .as_ref()
                    .unwrap()
                    .plan_display_name
                    .is_none()
            );
            assert!(
                state
                    .usage()
                    .snapshot
                    .as_ref()
                    .unwrap()
                    .rate_limit_tier
                    .is_none()
            );
            let earlier = state.start_probe(Trigger::Focus, now);
            assert!(
                state
                    .probe
                    .watch_login(LoginWatch::Ended { succeeded: true }, now)
            );
            let mut old = UsageSnapshot::state(UsageStatus::Ok, "", now + 1);
            old.plan = Some("Ultra 200x".into());
            old.plan_display_name = Some("Superseded display".into());
            drop(app.account_probed(earlier.answered(
                Outcome::Answered {
                    identity: None,
                    catalog: None,
                    snapshot: Box::new(old),
                },
                true,
            )));
            let state = app.account_ui.account_mut(&id).unwrap();
            assert!(
                state.probe.profile_pending(),
                "a read admitted before terminal completion cannot acknowledge its new profile invalidation"
            );
            assert!(
                state
                    .usage()
                    .snapshot
                    .as_ref()
                    .unwrap()
                    .plan_display_name
                    .is_none()
            );
            assert!(
                state.schedule().awaiting_login(now_ms()),
                "a newer pending profile generation keeps the existing verification watch alive"
            );
            let recipe = recipe_on(&app, &id);
            drop(app.account_reported(
                Provider::Claude,
                &recipe,
                vec![(claude_report(0.2), now + 2)],
            ));
            let state = app.account_ui.account_mut(&id).unwrap();
            assert!(
                state.schedule().awaiting_login(now_ms()),
                "partial quota events do not finish profile verification"
            );
            let failed = state.start_probe(Trigger::Focus, now + 2);
            drop(app.account_probed(failed.answered(
                Outcome::Failed("fixture invalidation failure".into()),
                false,
            )));
            let state = app.account_ui.account_mut(&id).unwrap();
            assert!(
                state.probe.profile_pending(),
                "failed invalidation remains pending"
            );
            let current = state.start_probe(Trigger::Focus, now + 3);
            let mut fresh = UsageSnapshot::state(UsageStatus::Ok, "", now + 4);
            fresh.plan_display_name = Some("Current DISPLAY / Preview".into());
            fresh.rate_limit_tier = Some("new-tier".into());
            drop(app.account_probed(current.answered(
                Outcome::Answered {
                    identity: None,
                    catalog: None,
                    snapshot: Box::new(fresh),
                },
                true,
            )));
            let state = app.account_ui.account(&id).unwrap();
            assert!(!state.probe.profile_pending());
            assert_eq!(state.plan().as_deref(), Some("Current DISPLAY / Preview"));
        }
    }
    #[test]
    fn restored_presence_invalidates_both_usage_ages_and_forces_a_fresh_queued_read() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.set_registry(Registry::default());
        app.refresh_ui.focused = true;
        let id = Account::system(Provider::Codex).id();
        let other = app.account_ui.add_managed_fixture(Provider::Codex, 929311);
        let now = now_ms();
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = false;
        state.usage_for_test().snapshot = Some(UsageSnapshot::state(
            UsageStatus::Ok,
            "recent cached answer",
            now,
        ));
        state.probe.set_inventory_time_for_test(now);
        state.schedule_for_test().observe(now);
        let busy = app
            .account_ui
            .begin_probe_for_test(&other, Trigger::Focus, now);
        drop(app.update_account_ui(Action::Located {
            generation: app.account_ui.discovery_generation,
            owners: app.account_ui.discovery_owners(),
            restored: vec![Restored {
                id: id.clone(),
                present: true,
                entry: None,
            }],
            installed: BTreeMap::from([(Provider::Codex, true)]),
        }));
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.probe.inventory_invalidated_for_test());
        assert!(state.probe.inventory_observed_at().is_none());
        assert_eq!(state.queued, Some(Trigger::Focus));
        drop(app.account_probed(busy.answered(
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(UsageStatus::Ok, "finished", now)),
            },
            false,
        )));
        assert!(app.account_ui.pending_probe_for_test(&id).unwrap().force());
    }
    #[test]
    fn usage_invalidation_survives_an_older_in_flight_reply_until_its_forced_successor_answers() {
        let mut app = context_inspector_test_app(false);
        app.account_ui.set_registry(Registry::default());
        app.refresh_ui.focused = true;
        let id = Account::system(Provider::Codex).id();
        let now = now_ms();
        let state = app.account_ui.account_mut(&id).unwrap();
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot =
            Some(UsageSnapshot::state(UsageStatus::Ok, "original", now));
        state.probe.set_inventory_time_for_test(now);
        let old = state.start_probe(Trigger::Focus, now);
        state.probe.invalidate_inventory();
        drop(app.probe_account(&id, Trigger::Focus, now + 1));
        assert_eq!(
            app.account_ui.account(&id).unwrap().queued,
            Some(Trigger::Focus)
        );
        drop(app.account_probed(old.clone().answered(
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::Ok,
                    "older admitted read",
                    now + 1,
                )),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert!(state.probe.inventory_invalidated_for_test());
        assert!(
            state.probe.inventory_observed_at().is_none(),
            "an older read cannot renew the invalidated full-reading age"
        );
        let fresh = state.probe.pending_for_test().unwrap().clone();
        assert!(!fresh.same(&old));
        assert!(fresh.force());
        drop(app.account_probed(fresh.answered(
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(UsageSnapshot::state(
                    UsageStatus::Ok,
                    "fresh current read",
                    now + 2,
                )),
            },
            false,
        )));
        let state = app.account_ui.account(&id).unwrap();
        assert!(!state.probe.inventory_invalidated_for_test());
        assert_eq!(state.probe.inventory_observed_at(), Some(now + 2));
    }
}
