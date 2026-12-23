//! Whether each agent can be put to work, as far as this window knows.
//!
//! Three things have to hold: its CLI is installed, one of its accounts is
//! signed in, and that was learned recently enough to say so. An agent is
//! [`Readiness::Ready`] only on a confirmed login that is still current; an
//! old or failed check reads as unconfirmed, never as ready. A check that
//! takes too long stops reading as "checking", so the person is told what is
//! known and can go on.

use super::*;

/// How long a check may run before what is known is said instead. A healthy
/// CLI answers in a few seconds, and an answer that comes later still counts.
const CHECK_WAIT: Millis = 15_000;

/// Whether an agent can be put to work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Readiness {
    /// An account is signed in, as of a current check.
    Ready,
    /// Signed in, with its usage limit reached for now.
    OutOfUsage,
    /// Being looked for, or asked whether it is signed in.
    Checking,
    /// It is installed and picks between accounts it signs in to by itself.
    SelfManaged,
    /// It is installed and answered, without saying who is signed in, as
    /// Codex does on an API key.
    Unreported,
    /// It is installed, and no current check says whether it is signed in.
    /// `signed_in_at` is when one last did.
    Unconfirmed { signed_in_at: Option<Millis> },
    /// It is installed and signed in to nothing. `again` when it was before.
    SignedOut { again: bool },
    /// Looking for its CLI brought no answer.
    Unknown,
    /// Its CLI is not installed where this window's conversations run.
    Missing,
}

impl Readiness {
    /// The most useful of an agent's accounts speaks for it.
    fn rank(self) -> u8 {
        match self {
            Self::Ready => 0,
            Self::OutOfUsage => 1,
            Self::Checking => 2,
            Self::SelfManaged => 3,
            Self::Unreported => 4,
            Self::Unconfirmed { .. } => 5,
            Self::SignedOut { .. } => 6,
            Self::Unknown => 7,
            Self::Missing => 8,
        }
    }

    /// Whether a conversation can be started on it now, on evidence.
    pub(in crate::app) fn is_ready(self) -> bool {
        matches!(
            self,
            Self::Ready | Self::OutOfUsage | Self::SelfManaged | Self::Unreported
        )
    }

    /// Whether a conversation on it is known to lead nowhere until the
    /// person installs it or signs in.
    pub(in crate::app) fn is_unusable(self) -> bool {
        matches!(self, Self::SignedOut { .. } | Self::Missing)
    }

    /// How early an agent is tried for a new conversation, among those that
    /// are not missing: one known signed out comes last, and one nothing was
    /// ever confirmed for comes after the others.
    pub(in crate::app) fn preference(self) -> u8 {
        match self {
            Self::SignedOut { .. } | Self::Missing => 2,
            Self::Unknown | Self::SelfManaged | Self::Unconfirmed { signed_in_at: None } => 1,
            Self::Ready
            | Self::OutOfUsage
            | Self::Checking
            | Self::Unreported
            | Self::Unconfirmed {
                signed_in_at: Some(_),
            } => 0,
        }
    }

    pub(in crate::app) fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::OutOfUsage => "Signed in, usage limit reached",
            Self::Checking => "Checking…",
            Self::SelfManaged => "Installed, keeps its own sign-ins",
            Self::Unreported | Self::Unconfirmed { signed_in_at: None } => {
                "Installed, sign-in not confirmed"
            }
            Self::Unconfirmed {
                signed_in_at: Some(_),
            } => "Signed in when last checked",
            Self::SignedOut { again: false } => "Not signed in",
            Self::SignedOut { again: true } => "Signed out",
            Self::Unknown => "Couldn't check",
            Self::Missing => "Not installed",
        }
    }
}

impl State {
    /// Whether `provider` can be put to work, by the best of its listed
    /// accounts.
    pub(in crate::app) fn readiness(&self, provider: Provider) -> Readiness {
        match self.installed.get(&provider) {
            Some(true) => {}
            // The interface's own `PATH` can lack what the person's shell
            // adds, so it only says an agent is absent once that is asked.
            Some(false) if !self.installed_provisional => return Readiness::Missing,
            Some(false) | None if self.waited() => return Readiness::Unknown,
            Some(false) | None => return Readiness::Checking,
        }
        if account::login::login_arguments(provider, false).is_none() {
            return Readiness::SelfManaged;
        }
        self.of(provider)
            .map(|account| self.account_readiness(account))
            .min_by_key(|readiness| readiness.rank())
            .unwrap_or(Readiness::SignedOut { again: false })
    }

    fn account_readiness(&self, account: &AccountState) -> Readiness {
        let now = self.now_ms;
        let usage = account.usage();
        let schedule = account.schedule();
        let running = schedule
            .started()
            .filter(|_| schedule.in_flight(now))
            .is_some_and(|started| now.saturating_sub(started) < CHECK_WAIT);
        let asked = running && account.probe.pending_trigger() == Some(Trigger::Manual);
        // A home nobody ever created has never been signed in to.
        let never_set_up = usage.absent_since.is_some();
        let Some(snapshot) = &usage.snapshot else {
            return if running {
                Readiness::Checking
            } else if never_set_up {
                Readiness::SignedOut { again: false }
            } else if usage.failure.is_some() || self.waited() {
                Readiness::Unconfirmed { signed_in_at: None }
            } else {
                Readiness::Checking
            };
        };
        // A stamp past this machine's clock is from before it was set back.
        let current = snapshot.observed_at <= now.saturating_add(schedule::CLOCK_SLACK)
            && now.saturating_sub(snapshot.observed_at) < schedule::DISPLAY_STALE_AFTER;
        if snapshot.status == UsageStatus::NeedsLogin {
            return if asked || (running && !current) {
                Readiness::Checking
            } else {
                Readiness::SignedOut {
                    again: usage.identity.is_some(),
                }
            };
        }
        if probe::confirms_login(usage.identity.as_ref(), snapshot.status) && !never_set_up {
            return match snapshot.status {
                _ if !current || usage.failure.is_some() => {
                    // A quiet retry of a check that failed changes nothing
                    // the person can use, so it doesn't flicker.
                    if asked || (running && usage.failure.is_none()) {
                        Readiness::Checking
                    } else {
                        Readiness::Unconfirmed {
                            signed_in_at: Some(snapshot.observed_at),
                        }
                    }
                }
                UsageStatus::Limited => Readiness::OutOfUsage,
                _ => Readiness::Ready,
            };
        }
        if asked || (running && !current) {
            Readiness::Checking
        } else if never_set_up {
            Readiness::SignedOut { again: false }
        } else {
            Readiness::Unreported
        }
    }

    /// Whether what this window set out to look for has had its time.
    fn waited(&self) -> bool {
        self.now_ms.saturating_sub(self.looking_since) >= CHECK_WAIT
    }

    /// Begins a wait: what is not known yet reads as being checked again.
    pub(in crate::app) fn look_again(&mut self) {
        self.now_ms = now_ms();
        self.looking_since = self.now_ms;
    }

    /// Counts a read of the accounts and their CLIs, whose answer alone is
    /// taken from now on.
    pub(super) fn begin_discovery(&mut self) -> u64 {
        self.discovery_generation = self.discovery_generation.wrapping_add(1);
        self.discovery_running = Some(Discovery::Asked);
        self.discovery_generation
    }

    /// Whether `account` can be asked again now. One just asked is left alone
    /// for a moment, by whatever asks.
    pub(in crate::app) fn can_check_again(&self, account: &AccountId) -> bool {
        self.account(account)
            .is_none_or(|state| state.schedule().manual_ready(self.now_ms))
    }

    /// The terminal the sign-in to `account` runs in, until its end is
    /// noticed.
    pub(in crate::app) fn sign_in_terminal_of(&self, account: &AccountId) -> Option<TerminalId> {
        self.account(account)?.sign_in_terminal
    }

    /// What `provider`'s last check ran into.
    pub(in crate::app) fn check_failure(&self, provider: Provider) -> Option<&str> {
        self.of(provider)
            .find_map(|account| account.usage().failure.as_deref())
    }

    /// The account the page's Sign in signs in: the CLI's own, which is the
    /// one a person means by "sign in to Codex".
    pub(in crate::app) fn sign_in_account(&self, provider: Provider) -> Option<AccountId> {
        account::login::login_arguments(provider, false)?;
        self.of(provider)
            .filter(|account| !account.account.is_brokered())
            .min_by_key(|account| !account.account.is_system())
            .map(|account| account.id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Millis = 1_790_000_000_000;

    fn installed(provider: Provider) -> (State, AccountId) {
        let mut state = State::new(None, None, None);
        state.now_ms = NOW;
        state.looking_since = NOW - CHECK_WAIT;
        state.installed.insert(provider, true);
        let id = Account::system(provider).id();
        (state, id)
    }

    fn answered(
        state: &mut State,
        id: &AccountId,
        status: UsageStatus,
        email: Option<&str>,
        at: Millis,
    ) {
        let usage = state.account_mut(id).unwrap().usage_for_test();
        usage.snapshot = Some(UsageSnapshot::state(status, "", at));
        usage.identity = email.map(|email| Identity {
            email: Some(email.into()),
            ..Identity::default()
        });
    }

    #[test]
    fn only_a_current_confirmed_login_is_ready() {
        let provider = Provider::Claude;
        let (mut state, id) = installed(provider);
        answered(
            &mut state,
            &id,
            UsageStatus::Ok,
            Some("me@example.com"),
            NOW,
        );
        assert_eq!(state.readiness(provider), Readiness::Ready);
        assert!(state.readiness(provider).is_ready());

        answered(
            &mut state,
            &id,
            UsageStatus::Limited,
            Some("me@example.com"),
            NOW,
        );
        assert_eq!(state.readiness(provider), Readiness::OutOfUsage);

        // Yesterday's answer is not today's.
        let old = NOW - schedule::DISPLAY_STALE_AFTER;
        answered(
            &mut state,
            &id,
            UsageStatus::Ok,
            Some("me@example.com"),
            old,
        );
        let stale = Readiness::Unconfirmed {
            signed_in_at: Some(old),
        };
        assert_eq!(state.readiness(provider), stale);
        assert!(!stale.is_ready() && !stale.is_unusable());

        // Nor is one a later check failed to repeat.
        answered(
            &mut state,
            &id,
            UsageStatus::Ok,
            Some("me@example.com"),
            NOW - 1,
        );
        state.account_mut(&id).unwrap().usage_for_test().failure = Some("timed out".into());
        assert_eq!(
            state.readiness(provider),
            Readiness::Unconfirmed {
                signed_in_at: Some(NOW - 1)
            }
        );
    }

    #[test]
    fn a_check_reads_as_running_only_for_so_long() {
        let provider = Provider::Codex;
        let (mut state, id) = installed(provider);
        // Never asked, and not long since looking began.
        state.looking_since = NOW;
        assert_eq!(state.readiness(provider), Readiness::Checking);
        state
            .account_mut(&id)
            .unwrap()
            .start_probe(Trigger::Focus, NOW);
        state.now_ms = NOW + CHECK_WAIT - 1;
        assert_eq!(state.readiness(provider), Readiness::Checking);
        // The CLI still has not answered: what is known is said instead.
        state.now_ms = NOW + CHECK_WAIT;
        assert_eq!(
            state.readiness(provider),
            Readiness::Unconfirmed { signed_in_at: None }
        );
        assert_eq!(
            state.readiness(provider).label(),
            "Installed, sign-in not confirmed"
        );
        // Its answer still counts when it comes.
        answered(
            &mut state,
            &id,
            UsageStatus::Ok,
            Some("me@example.com"),
            NOW,
        );
        assert_eq!(state.readiness(provider), Readiness::Ready);
    }

    #[test]
    fn an_agent_is_missing_only_once_the_shell_was_asked() {
        let provider = Provider::Muse;
        let mut state = State::new(None, None, None);
        state.now_ms = NOW;
        state.looking_since = NOW;
        assert_eq!(state.readiness(provider), Readiness::Checking);
        state.installed.insert(provider, false);
        state.installed_provisional = true;
        assert_eq!(state.readiness(provider), Readiness::Checking);
        // Nor does a shell that is slow to answer make it absent.
        state.now_ms = NOW + CHECK_WAIT;
        assert_eq!(state.readiness(provider), Readiness::Unknown);
        assert!(!state.readiness(provider).is_unusable());
        state.installed_provisional = false;
        assert_eq!(state.readiness(provider), Readiness::Missing);

        // Discovery that never answers is not an absence.
        state.installed.clear();
        state.now_ms = NOW + CHECK_WAIT;
        assert_eq!(state.readiness(provider), Readiness::Unknown);
    }

    #[test]
    fn a_login_the_agent_refused_or_never_had_is_not_signed_in() {
        for provider in [Provider::Claude, Provider::Codex, Provider::Muse] {
            let (mut state, id) = installed(provider);
            answered(&mut state, &id, UsageStatus::NeedsLogin, None, NOW);
            assert_eq!(
                state.readiness(provider),
                Readiness::SignedOut { again: false }
            );
            assert!(state.readiness(provider).is_unusable());
            answered(
                &mut state,
                &id,
                UsageStatus::NeedsLogin,
                Some("me@example.com"),
                NOW,
            );
            assert_eq!(
                state.readiness(provider),
                Readiness::SignedOut { again: true }
            );
        }
        // Installed, with a home nothing ever wrote.
        let (mut state, id) = installed(Provider::Codex);
        answered(&mut state, &id, UsageStatus::Unavailable, None, NOW);
        assert_eq!(state.readiness(Provider::Codex), Readiness::Unreported);
        state
            .account_mut(&id)
            .unwrap()
            .usage_for_test()
            .absent_since = Some(NOW);
        assert_eq!(
            state.readiness(Provider::Codex),
            Readiness::SignedOut { again: false }
        );
    }

    #[test]
    fn muse_is_ready_without_naming_an_account_and_omp_signs_in_by_itself() {
        let (mut state, id) = installed(Provider::Muse);
        answered(&mut state, &id, UsageStatus::Ok, None, NOW);
        assert_eq!(state.readiness(Provider::Muse), Readiness::Ready);
        assert_eq!(state.sign_in_account(Provider::Muse), Some(id));

        let (state, _) = installed(Provider::Omp);
        assert_eq!(state.readiness(Provider::Omp), Readiness::SelfManaged);
        assert_eq!(state.sign_in_account(Provider::Omp), None);
    }

    #[test]
    fn the_best_account_speaks_for_its_agent() {
        let provider = Provider::Claude;
        let (mut state, system) = installed(provider);
        answered(&mut state, &system, UsageStatus::NeedsLogin, None, NOW);
        let added = state.add_managed_fixture(provider, 911);
        answered(
            &mut state,
            &added,
            UsageStatus::Ok,
            Some("work@example.com"),
            NOW,
        );
        assert_eq!(state.readiness(provider), Readiness::Ready);
        assert_eq!(state.sign_in_account(provider), Some(system));
    }
}
