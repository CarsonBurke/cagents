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
mod tests;

#[cfg(test)]
mod app_tests;
