//! A closed pane's terminal is released in the background.
//!
//! Close always closes. When the daemon can't release a pane's terminal as
//! the pane closes, because it can't be reached or can't say yet that the
//! terminal is gone, the pane goes anyway, and the window owes the daemon
//! that release. It keeps the debt with the workspace, so a restart still
//! pays it, and asks again, one terminal at a time: when the window opens,
//! once the daemon answers again, once the computer wakes, and, while a
//! release can't be made, after a wait that doubles from a minute up to a
//! quarter of an hour, each release on its own schedule.
//!
//! The release is the same identity-checked request the pane's Close made,
//! so it only ever ends the terminal that pane showed. A shared pane's
//! removal that has no word from the daemon on its terminal yet waits for
//! the release in the window's saved outbox, so other windows drop the pane
//! only once its terminal is released. One whose Close already names the
//! exact worker it stops goes at once, as other windows can tell from it
//! which terminal is gone. If another window
//! runs the pane's terminal now, the pane stays closed here and stays there.
//!
//! A close that the registry won't take, as when another window changed the
//! pane meanwhile, closes the pane here only, the same way.
use super::*;
use crate::device::DeviceKey;
use crate::model::{DeferredPaneRemoval, ReleasingTerminal};
use crate::workspace_model::removal::{TerminalCleanupAuthority, TerminalRemovalReceipt};

/// How long the window waits to ask again for a release that couldn't be
/// made: a minute after the first try, doubling with each one after it.
const FIRST_WAIT: Duration = Duration::from_secs(60);
/// The longest wait between two asks for the same release.
const LONGEST_WAIT: Duration = Duration::from_secs(15 * 60);

/// Why Close kept a terminal that hasn't ended while the views this window
/// shows were still loading.
fn running_kept_until_views(pane: Option<&str>) -> String {
    let subject = pane.unwrap_or("This terminal");
    format!(
        "{subject} may still be running, and Cagents is still finding out whether other windows show it, so it was kept open. Close it again once Cagents has finished connecting."
    )
}

/// The device whose daemon alone is asked for `release`.
pub(super) fn release_device(release: &ReleasingTerminal) -> DeviceKey {
    release.device.map_or(DeviceKey::Primary, DeviceKey::Device)
}

/// How long to wait after a release's `failures`-th try in a row couldn't
/// make it.
pub(super) fn release_wait(failures: u32) -> Duration {
    FIRST_WAIT
        .checked_mul(1 << failures.saturating_sub(1).min(16))
        .map_or(LONGEST_WAIT, |wait| wait.min(LONGEST_WAIT))
}

/// How a background release went.
#[derive(Debug, Clone)]
pub enum ReleaseOutcome {
    /// The daemon released the terminal or proved it gone, with its receipt
    /// for a shared pane's removal.
    Released(Option<TerminalRemovalReceipt>),
    /// Another window runs the pane's terminal now. It is left to that one.
    SourceChanged,
    /// Not released yet, for the reason given. `quiet` when that is
    /// expected and waits without telling anyone: what runs in the terminal
    /// is still going, or the daemon is away, which the daemon's own status
    /// already says.
    NotYet { reason: String, quiet: bool },
    /// This window can never make it, as a session's own window can't prove
    /// a terminal gone, nor any window one on another computer yet. It is
    /// dropped, and the person told where to check.
    Unprovable(super::daemon_recovery::Unprovable),
}

impl ReleaseOutcome {
    pub(super) fn still_active() -> Self {
        Self::NotYet {
            reason: "its processes are still running".into(),
            quiet: true,
        }
    }

    pub(super) fn daemon_away(reason: String) -> Self {
        Self::NotYet {
            reason,
            quiet: true,
        }
    }

    pub(super) fn failed(reason: String) -> Self {
        Self::NotYet {
            reason,
            quiet: false,
        }
    }
}

/// Where a closed pane may still show, for a release that finds its
/// terminal adopted by a restarted daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shown {
    /// Another window may show it, and holds its terminal.
    Elsewhere,
    /// Its removal is still on its way to the registry: the release waits
    /// for it.
    RemovalOnItsWay,
    /// No window shows it: its terminal is this window's alone to release.
    Nowhere,
}

/// A release that couldn't be made, and when it is asked for again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Backoff {
    /// Tries in a row that couldn't make it.
    pub(super) failures: u32,
    /// When it is asked for again.
    pub(super) next: Instant,
}

/// The background releases under way, and the closes about to owe one.
#[derive(Debug, Default)]
pub(super) struct Releases {
    /// Releases owed by panes whose removal has not committed yet. Each is
    /// owed once its pane is gone, and dropped if the pane stays.
    staged: HashMap<CardId, ReleasingTerminal>,
    /// Panes that close here only, leaving the registry and the daemon as
    /// they are, until their removal commits or is given up.
    here_only: HashSet<CardId>,
    /// Panes closing before their views answered, as they closed, whose
    /// removal is captured once they have.
    staged_deferrals: HashMap<CardId, DeferredPaneRemoval>,
    /// Staged releases the daemon wasn't asked for as their pane closed,
    /// which are asked for at once rather than after a wait.
    unasked: HashSet<CardId>,
    /// The release being asked for now.
    in_flight: Option<CardId>,
    /// Releases that couldn't be made, each waiting to be asked for again.
    backoff: HashMap<CardId, Backoff>,
    /// Releases whose views haven't answered yet, asked for again once they
    /// have.
    awaiting_views: HashSet<CardId>,
    /// Releases whose failure the person has been told about, once each.
    reported: HashSet<CardId>,
    /// The instant the timer that is out fires.
    due: Option<Instant>,
}

impl Cagents {
    /// What `card`'s Close owes the terminal it held, should the daemon not
    /// release it now.
    pub(super) fn owed_release(
        &self,
        card: CardId,
        source: TerminalSession,
        proof: Option<HostSessionProof>,
        allow_active: bool,
        leave: Vec<crate::upgrade::UnreadableProcess>,
    ) -> ReleasingTerminal {
        ReleasingTerminal {
            card,
            source,
            proof,
            authority: Some(self.terminal_cleanup_authority(card)),
            last_worker: None,
            probe_only: false,
            allow_active,
            leave,
            device: match crate::device::registry().canonical(self.card_device(card)) {
                DeviceKey::Primary => None,
                DeviceKey::Device(device) => Some(device),
            },
        }
    }

    /// Closes `card` now and owes its terminal `release`: the window asks
    /// the daemon for it in the background, and a shared pane's removal
    /// waits for it. One the close `asked` for just now is asked for again
    /// after a wait; one it didn't, at once.
    pub(super) fn close_pane_releasing_later(
        &mut self,
        card: CardId,
        release: ReleasingTerminal,
        asked: bool,
    ) -> Task<Message> {
        if asked {
            self.terminal_recovery.releases.unasked.remove(&card);
        } else {
            self.terminal_recovery.releases.unasked.insert(card);
        }
        if matches!(
            release.authority,
            Some(TerminalCleanupAuthority::Shared { .. })
        ) {
            self.hold_shared_removal_for_release(card);
        }
        self.terminal_recovery.releases.staged.insert(card, release);
        self.terminal_close_state.closed_cards.insert(card);
        self.request_card_removal(card)
    }

    /// Owes the daemon's receipt for the terminal of `card`, which it closed
    /// with the worktree it ran in, when the captured removal of its shared
    /// pane waits for one. This only proves the terminal gone.
    pub(super) fn owe_closed_terminal_receipt(&mut self, card: CardId) {
        if !self.shared_terminal_removal_needs_receipt(card) {
            return;
        }
        let Some(CardKind::Terminal(session)) =
            self.card_state(card).map(|state| state.kind.clone())
        else {
            return;
        };
        let proof = session.continuity.live_proof();
        let mut release = self.owed_release(card, session, proof, false, Vec::new());
        release.probe_only = release.proof.is_some();
        self.hold_shared_removal_for_release(card);
        self.terminal_recovery.releases.unasked.insert(card);
        self.terminal_recovery.releases.staged.insert(card, release);
    }

    /// Closes `card` here only: the registry keeps what it shows, and the
    /// daemon what it runs, for the windows that show it still.
    pub(super) fn close_pane_here(&mut self, card: CardId) -> Task<Message> {
        self.shared_views.removals.remove(&card);
        self.terminal_recovery.releases.here_only.insert(card);
        self.terminal_close_state.closed_cards.insert(card);
        self.request_card_removal(card)
    }

    /// Whether the daemon refusing `card`'s close as changed means another
    /// window runs its terminal now, so the pane may close here only. A pane
    /// this window alone shows has no other window to leave it to: it stays,
    /// and says why.
    pub(super) fn source_changed_elsewhere(&self, card: CardId) -> bool {
        matches!(self.shared_views.removals.get(&card), Some(Some(_)))
            || self.listed_in_registry(card)
    }

    /// Whether `card` is closing here only.
    pub(super) fn closes_here_only(&self, card: CardId) -> bool {
        self.terminal_recovery.releases.here_only.contains(&card)
    }

    /// `card`'s removal committed: the release its close staged is owed now,
    /// and kept with the workspace. A pane closed here only says where it
    /// stays.
    pub(super) fn commit_terminal_release(&mut self, card: CardId) -> Task<Message> {
        let here_only = self.terminal_recovery.releases.here_only.remove(&card);
        if let Some(deferred) = self
            .terminal_recovery
            .releases
            .staged_deferrals
            .remove(&card)
        {
            // Where it shows is decided once its views answer.
            Arc::make_mut(&mut self.durable)
                .deferred_pane_removals
                .insert(card, deferred);
        } else if here_only && self.listed_in_registry(card) {
            let title = self
                .card_state(card)
                .map(|state| self.card_display_title(state).to_owned());
            self.notices.record(TransientNotice::warning(
                Raised::Asked,
                super::shared_views::pane_closed_here_kept_elsewhere(title.as_deref()),
            ));
        }
        let Some(release) = self.terminal_recovery.releases.staged.remove(&card) else {
            return Task::none();
        };
        let unasked = self.terminal_recovery.releases.unasked.remove(&card);
        let undecided = release.authority.is_none();
        let releasing = &mut Arc::make_mut(&mut self.durable).releasing_terminals;
        releasing.retain(|owed| owed.card != card || owed.source.id != release.source.id);
        releasing.push(release);
        if undecided || unasked {
            // Nothing was asked yet: it goes now, or once its views have
            // answered.
            self.terminal_recovery.releases.backoff.remove(&card);
            return self.next_terminal_release();
        }
        // Its close asked for it just now, and couldn't make it.
        let next = Instant::now() + release_wait(1);
        self.terminal_recovery
            .releases
            .backoff
            .insert(card, Backoff { failures: 1, next });
        self.arm_terminal_release_at(next)
    }

    /// `card`'s removal was given up, so it owes nothing.
    pub(super) fn drop_staged_terminal_release(&mut self, card: CardId) {
        self.terminal_recovery.releases.staged.remove(&card);
        self.terminal_recovery.releases.here_only.remove(&card);
        self.terminal_recovery
            .releases
            .staged_deferrals
            .remove(&card);
        self.terminal_recovery.releases.unasked.remove(&card);
    }

    /// The operation the tombstone of `card`, closing before its views
    /// answered, names, so its removal can be published under it later.
    pub(super) fn deferred_removal_operation(
        &self,
        card: CardId,
    ) -> Option<crate::model::OperationId> {
        self.terminal_recovery
            .releases
            .staged_deferrals
            .get(&card)
            .map(|deferred| deferred.operation)
    }

    /// Lets Close go ahead on a pane whose shared removal couldn't be
    /// captured, as one whose views haven't answered yet, or that another
    /// window changed meanwhile. Once they have answered, a pane no view
    /// shows closes as this window's own, and one another window has given
    /// something else closes here only, staying where it shows. Before they
    /// have, a pane closes at once, and its removal, and an ended terminal's
    /// release, wait for them. A running terminal, which Close would have to
    /// stop, stays, as does a pane whose removal is held up only for now, as
    /// while its terminal's start is still on its way to the registry. An
    /// ended terminal's release may end what still runs for it, as a paired
    /// conversation's work, only if `allow_active`, as Close itself may.
    pub(super) fn close_despite_refused_capture(
        &mut self,
        card: CardId,
        allow_active: bool,
    ) -> bool {
        let Some(state) = self.card_state(card) else {
            return false;
        };
        if matches!(state.kind, CardKind::Chat(_)) {
            return false;
        }
        let ended = self.ended_terminal(card).cloned();
        let running = matches!(state.kind, CardKind::Terminal(_)) && ended.is_none();
        let Some(pane) = crate::workspace_model::views::Pane::from_card(
            state,
            self.durable.card_scopes.get(&card).cloned(),
        ) else {
            return false;
        };
        // A restored pane the registry hasn't answered for yet is held as
        // possibly shared until it has.
        if self.shared_views_unanswered() || self.shared_views.held_ended.contains(&card) {
            if running {
                let message = running_kept_until_views(self.notice_pane_name(card).as_deref());
                self.report_close_kept_while(
                    card,
                    CloseKeptCondition::ViewsConnecting,
                    TransientNotice::warning(Raised::Asked, message),
                );
                return false;
            }
            if let Some(session) = ended {
                let mut release = self.owed_release(card, session, None, allow_active, Vec::new());
                release.authority = None;
                self.terminal_recovery.releases.staged.insert(card, release);
            }
            self.shared_views.removals.remove(&card);
            self.terminal_recovery.releases.here_only.insert(card);
            self.terminal_recovery.releases.staged_deferrals.insert(
                card,
                DeferredPaneRemoval {
                    pane,
                    operation: crate::model::OperationId::new(),
                },
            );
        } else {
            match self.removal_standing(card, &pane) {
                super::shared_views::RemovalStanding::Unlisted => {
                    self.shared_views.removals.insert(card, None);
                }
                super::shared_views::RemovalStanding::Changed if !running => {
                    self.shared_views.removals.remove(&card);
                    self.terminal_recovery.releases.here_only.insert(card);
                }
                _ => return false,
            }
        }
        self.resolve_notice(NoticeKey::CloseKept(card));
        true
    }

    /// Whether the views this window shows haven't all answered yet, so
    /// whether another window shows a pane isn't known.
    /// A daemon without a shared registry has answered for good: no other
    /// window shows a pane through it.
    pub(super) fn shared_views_unanswered(&self) -> bool {
        self.shared_registry_connecting()
            || (!self.shared_views.registry_unavailable
                && self.shared_views_startup_hold().is_some())
    }

    /// The views have answered: each pane closed before they had is removed
    /// where a view shows it as it closed, from the outbox, after its
    /// terminal's release if it owes one. One no view shows was this
    /// window's own. One a view shows holding something else now stays
    /// there, its terminal with it. Whether any was decided.
    pub(super) fn settle_deferred_removals(&mut self) -> bool {
        if self.durable.deferred_pane_removals.is_empty() || self.shared_views_unanswered() {
            return false;
        }
        let mut settled = false;
        for (card, deferred) in self.durable.deferred_pane_removals.clone() {
            let decided = match self.capture_deferred_removal(card, &deferred.pane) {
                super::shared_views::DeferredCapture::Wait => continue,
                super::shared_views::DeferredCapture::Unlisted => {
                    self.set_release_authority(card, TerminalCleanupAuthority::Local);
                    true
                }
                super::shared_views::DeferredCapture::Captured => {
                    let authority = self.terminal_cleanup_authority(card);
                    self.hold_shared_removal_for_release(card);
                    if let Some(close) = self.shared_views.detached_closes.get_mut(&card) {
                        close.operation = deferred.operation;
                        let close = close.clone();
                        Arc::make_mut(&mut self.durable)
                            .pending_pane_closes
                            .insert(card, close);
                    }
                    self.set_release_authority(card, authority);
                    true
                }
                super::shared_views::DeferredCapture::Changed => {
                    let owed: Vec<_> = self
                        .durable
                        .releasing_terminals
                        .iter()
                        .filter(|release| release.card == card)
                        .map(|release| release.source.id)
                        .collect();
                    for terminal in owed {
                        self.forget_terminal_release(card, terminal);
                    }
                    self.report_closed_here_only(card);
                    true
                }
            };
            if decided {
                Arc::make_mut(&mut self.durable)
                    .deferred_pane_removals
                    .remove(&card);
                settled = true;
            }
        }
        if settled {
            self.persist();
        }
        settled
    }

    fn set_release_authority(&mut self, card: CardId, authority: TerminalCleanupAuthority) {
        for release in &mut Arc::make_mut(&mut self.durable).releasing_terminals {
            if release.card == card && release.authority.is_none() {
                release.authority = Some(authority.clone());
            }
        }
    }

    /// Whether a closed pane or an owed release waits for the views to
    /// answer. Checked first, so a settled window does no more work.
    pub(super) fn terminal_releases_undecided(&self) -> bool {
        !self.durable.deferred_pane_removals.is_empty()
            || !self.terminal_recovery.releases.awaiting_views.is_empty()
    }

    /// Asks again for the releases that waited for their views, now that
    /// they may have answered, leaving the others' waits as they are.
    pub(super) fn release_undecided_terminals(&mut self) -> Task<Message> {
        let settled = self.settle_deferred_removals();
        if !settled && self.terminal_recovery.releases.awaiting_views.is_empty() {
            return Task::none();
        }
        self.terminal_recovery.releases.awaiting_views.clear();
        self.next_terminal_release()
    }

    /// Asks for the releases the window owes, from the first: as the window
    /// opens, once the daemon answers again, and once the computer wakes.
    /// Each is asked for at once, its wait starting over.
    pub(super) fn release_owed_terminals(&mut self) -> Task<Message> {
        self.settle_deferred_removals();
        self.terminal_recovery.releases.backoff.clear();
        self.terminal_recovery.releases.awaiting_views.clear();
        self.next_terminal_release()
    }

    /// Asks at once for the releases owed to `device`, which answers again,
    /// their waits starting over. The others keep theirs.
    pub(super) fn release_owed_terminals_on(&mut self, device: DeviceKey) -> Task<Message> {
        let registry = crate::device::registry();
        let device = registry.canonical(device);
        let owed: Vec<CardId> = self
            .durable
            .releasing_terminals
            .iter()
            .filter(|release| registry.canonical(release_device(release)) == device)
            .map(|release| release.card)
            .collect();
        if owed.is_empty() {
            return Task::none();
        }
        for card in owed {
            self.terminal_recovery.releases.backoff.remove(&card);
        }
        self.next_terminal_release()
    }

    /// Asks for the next release owed whose wait is over. One goes at a
    /// time. Once none is left to ask for now, the timer is set for the
    /// soonest wait to end.
    fn next_terminal_release(&mut self) -> Task<Message> {
        if self.terminal_recovery.releases.in_flight.is_some() {
            return Task::none();
        }
        let now = Instant::now();
        loop {
            let Some(release) = self
                .durable
                .releasing_terminals
                .iter()
                .find(|release| {
                    !self
                        .terminal_recovery
                        .releases
                        .awaiting_views
                        .contains(&release.card)
                        && self
                            .terminal_recovery
                            .releases
                            .backoff
                            .get(&release.card)
                            .is_none_or(|backoff| backoff.next <= now)
                })
                .cloned()
            else {
                return self.arm_next_terminal_release();
            };
            let authority = match release.authority.clone() {
                Some(authority) => authority,
                None => match self.release_authority_once_known(release.card) {
                    Some(Some(authority)) => authority,
                    // Its views haven't answered yet; the release pass asks
                    // again once they have.
                    None => {
                        self.terminal_recovery
                            .releases
                            .awaiting_views
                            .insert(release.card);
                        continue;
                    }
                    // Another window shows it: nothing here to release.
                    Some(None) => {
                        self.forget_terminal_release(release.card, release.source.id);
                        self.report_closed_here_only(release.card);
                        continue;
                    }
                },
            };
            self.terminal_recovery.releases.in_flight = Some(release.card);
            let card = release.card;
            let terminal = release.source.id;
            let shown = self.where_shown(card);
            let endpoint = crate::device::registry().resolve(release_device(&release));
            return cosmic::task::future(async move {
                let outcome = tokio::task::spawn_blocking(move || {
                    super::terminal_close::release_owed_terminal(
                        endpoint, &release, &authority, shown,
                    )
                })
                .await
                .unwrap_or_else(|error| ReleaseOutcome::failed(error.to_string()));
                Message::TerminalReleased {
                    card,
                    terminal,
                    outcome,
                }
            });
        }
    }

    /// Whether a pane closed before its views answered was this window's
    /// alone, once they have: `None` while they haven't; `Some(None)` when
    /// a view shows it, so another window may run it; else what releases it.
    /// A pane the window still holds as possibly shared, or whose creation
    /// is still on its way to the registry, isn't known to be its own yet.
    fn release_authority_once_known(
        &self,
        card: CardId,
    ) -> Option<Option<TerminalCleanupAuthority>> {
        if self.shared_views_unanswered() || self.durable.deferred_pane_removals.contains_key(&card)
        {
            return None;
        }
        if self.shared_views.registry_unavailable {
            return Some(Some(TerminalCleanupAuthority::Local));
        }
        if self.listed_in_registry(card) {
            return Some(None);
        }
        if self.registry_may_list(card) {
            return None;
        }
        Some(Some(TerminalCleanupAuthority::Local))
    }

    /// Where closed pane `card` may still show, as far as this window can
    /// tell, for a release that finds its terminal adopted.
    pub(super) fn where_shown(&self, card: CardId) -> Shown {
        match self.durable.pending_pane_closes.get(&card) {
            // Its removal goes on its own, once the registry is reached.
            Some(close) if !self.close_awaits_release(card, close) => Shown::RemovalOnItsWay,
            Some(_) => Shown::Elsewhere,
            None if self.shared_views_unanswered()
                || self.listed_in_registry(card)
                || self.registry_may_list(card) =>
            {
                Shown::Elsewhere
            }
            None => Shown::Nowhere,
        }
    }

    /// A release the daemon answered, or that couldn't reach it.
    pub(super) fn terminal_released(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        outcome: ReleaseOutcome,
    ) -> Task<Message> {
        if self.terminal_recovery.releases.in_flight == Some(card) {
            self.terminal_recovery.releases.in_flight = None;
        }
        let owed = self
            .durable
            .releasing_terminals
            .iter()
            .any(|release| release.card == card && release.source.id == terminal);
        if owed {
            match outcome {
                ReleaseOutcome::Released(receipt) => {
                    if !self.complete_held_removal(card, receipt) {
                        // Released, but the registry holds another source
                        // for the pane now: it stays there.
                        self.report_closed_here_only(card);
                    }
                    self.forget_terminal_release(card, terminal);
                }
                // The registry it was captured from has been replaced, as
                // when it was seeded again: whether another window shows the
                // pane is decided again against the one there is now.
                ReleaseOutcome::SourceChanged
                    if self.release_from_replaced_registry(card, terminal) =>
                {
                    self.settle_held_removal(card);
                    // A decision made again starts its wait over.
                    self.terminal_recovery.releases.backoff.remove(&card);
                    // What the close was allowed to stop was decided
                    // against the registry it saw. Another window may show
                    // the pane without having listed it in this one yet, so
                    // the release only proves the terminal gone from now on.
                    for release in &mut Arc::make_mut(&mut self.durable).releasing_terminals {
                        if release.card == card && release.source.id == terminal {
                            release.authority = None;
                            release.probe_only = true;
                        }
                    }
                    self.persist();
                }
                ReleaseOutcome::SourceChanged => {
                    self.settle_held_removal(card);
                    self.report_closed_here_only(card);
                    self.forget_terminal_release(card, terminal);
                }
                ReleaseOutcome::Unprovable(unprovable) => {
                    // Without a proof there is no receipt for a shared
                    // removal either: it closed here only.
                    self.settle_held_removal(card);
                    self.forget_terminal_release(card, terminal);
                    let subject = self.released_terminal_subject(card);
                    let check = match unprovable {
                        super::daemon_recovery::Unprovable::Here => "a local Cagents window",
                        super::daemon_recovery::Unprovable::OnAnotherComputer => {
                            "a Cagents window on the computer it ran on"
                        }
                    };
                    self.notices.record(TransientNotice::warning(Raised::Background, format!(
                        "This window can't confirm that {subject} has ended. Check it from {check}."
                    )));
                }
                ReleaseOutcome::NotYet { reason, quiet } => {
                    tracing::info!(%card, %reason, quiet, "a closed pane's terminal isn't released yet");
                    let failures = self
                        .terminal_recovery
                        .releases
                        .backoff
                        .get(&card)
                        .map_or(0, |backoff| backoff.failures)
                        .saturating_add(1);
                    self.terminal_recovery.releases.backoff.insert(
                        card,
                        Backoff {
                            failures,
                            next: Instant::now() + release_wait(failures),
                        },
                    );
                    // Still running, or the daemon away, is expected and
                    // waits quietly. Anything else is said once, as the
                    // window keeps trying.
                    if quiet {
                        // Waiting on what still runs, or on the daemon, isn't
                        // a failure: the notice no longer counts it.
                        self.stop_reporting_release(card);
                    } else if self.terminal_recovery.releases.reported.insert(card) {
                        self.report_release_failures();
                    }
                }
            }
        }
        self.next_terminal_release()
    }

    /// Whether the release owed for `card`'s `terminal` was captured from a
    /// registry other than the one there is now.
    fn release_from_replaced_registry(&self, card: CardId, terminal: TerminalId) -> bool {
        self.durable.releasing_terminals.iter().any(|release| {
            release.card == card
                && release.source.id == terminal
                && matches!(&release.authority, Some(TerminalCleanupAuthority::Shared {
                    capture: Some(capture),
                    ..
                }) if capture.registry != self.workspace_model.identity)
        })
    }

    /// The registry may show a pane this window closed, as another window
    /// runs it now.
    fn report_closed_here_only(&mut self, card: CardId) {
        if !self.listed_in_registry(card) {
            return;
        }
        let title = self
            .card_state(card)
            .map(|state| self.card_display_title(state).to_owned());
        self.notices.record(TransientNotice::warning(
            Raised::Background,
            super::shared_views::pane_closed_here_kept_elsewhere(title.as_deref()),
        ));
    }

    /// The releases told of keep failing for a reason other than their
    /// terminals still running. Their panes stay closed, and the window keeps
    /// trying. What went wrong is logged; the person is told what it means
    /// for them, in one notice that always counts the releases still failing.
    fn report_release_failures(&mut self) {
        let failing = self.terminal_recovery.releases.reported.len();
        let message = if failing > 1 {
            format!(
                "Cagents couldn't finish closing the terminals of {failing} closed panes yet. It will keep trying in the background."
            )
        } else if let Some(&card) = self.terminal_recovery.releases.reported.iter().next() {
            // Only a release that may stop its terminal is said to: not one
            // that only checks whether it has ended, nor one beside
            // processes the person chose to leave running.
            let stops = self.durable.releasing_terminals.iter().any(|release| {
                release.card == card
                    && release.proof.is_some()
                    && !release.probe_only
                    && release.leave.is_empty()
            });
            let subject = self.released_terminal_subject(card);
            if stops {
                format!(
                    "Cagents couldn't stop {subject} yet. It will keep trying in the background."
                )
            } else {
                format!(
                    "Cagents couldn't finish cleaning up {subject} yet. It will keep trying in the background."
                )
            }
        } else {
            self.resolve_notice(NoticeKey::TerminalRelease);
            return;
        };
        self.notices.record(
            TransientNotice::warning(Raised::Background, message)
                .with_key(NoticeKey::TerminalRelease),
        );
    }

    /// How a notice names the terminal of closed pane `card`.
    fn released_terminal_subject(&self, card: CardId) -> String {
        self.notice_pane_name(card).map_or_else(
            || "a closed pane's terminal".to_owned(),
            |name| format!("the terminal of {name}"),
        )
    }

    /// The notice no longer tells of `card`'s release. Once it tells of
    /// none, it goes; until then, one still showing counts those left.
    fn stop_reporting_release(&mut self, card: CardId) {
        if self.terminal_recovery.releases.reported.remove(&card)
            && (self.terminal_recovery.releases.reported.is_empty()
                || self.notice_stands(NoticeKey::TerminalRelease))
        {
            self.report_release_failures();
        }
    }

    /// Drops what the window owed `card`'s terminal `terminal`, and saves
    /// that.
    fn forget_terminal_release(&mut self, card: CardId, terminal: TerminalId) {
        self.terminal_recovery.releases.backoff.remove(&card);
        self.terminal_recovery.releases.awaiting_views.remove(&card);
        self.stop_reporting_release(card);
        Arc::make_mut(&mut self.durable)
            .releasing_terminals
            .retain(|release| release.card != card || release.source.id != terminal);
        self.persist();
    }

    /// Nothing owed can be asked for now: the timer is set for the soonest
    /// wait to end. A release waiting on its views has none; the release
    /// pass asks for it once they answer.
    fn arm_next_terminal_release(&mut self) -> Task<Message> {
        let soonest = self
            .durable
            .releasing_terminals
            .iter()
            .filter(|release| {
                !self
                    .terminal_recovery
                    .releases
                    .awaiting_views
                    .contains(&release.card)
            })
            .filter_map(|release| self.terminal_recovery.releases.backoff.get(&release.card))
            .map(|backoff| backoff.next)
            .min();
        match soonest {
            Some(next) => self.arm_terminal_release_at(next),
            None => {
                self.terminal_recovery.releases.due = None;
                Task::none()
            }
        }
    }

    /// Sets the timer for `due`, unless one is out that fires by then.
    fn arm_terminal_release_at(&mut self, due: Instant) -> Task<Message> {
        if self
            .terminal_recovery
            .releases
            .due
            .is_some_and(|armed| armed <= due)
        {
            return Task::none();
        }
        self.terminal_recovery.releases.due = Some(due);
        cosmic::task::future(async move {
            tokio::time::sleep_until(due.into()).await;
            Message::TerminalReleaseDue(due)
        })
    }

    /// The timer armed for `due` fired. One that a later arming replaced
    /// still fires, and has nothing left to do.
    pub(super) fn terminal_release_due(&mut self, due: Instant) -> Task<Message> {
        if self.terminal_recovery.releases.due != Some(due) {
            return Task::none();
        }
        self.terminal_recovery.releases.due = None;
        self.next_terminal_release()
    }

    /// Whether a release is owed, which the wake watch waits on.
    pub(super) fn terminal_releases_owed(&self) -> bool {
        !self.durable.releasing_terminals.is_empty()
    }

    /// The pane whose terminal's release is being asked for now.
    #[cfg(test)]
    pub(super) fn terminal_release_in_flight(&self) -> Option<CardId> {
        self.terminal_recovery.releases.in_flight
    }

    /// The instant the release timer that is out fires.
    #[cfg(test)]
    pub(super) fn terminal_release_timer(&self) -> Option<Instant> {
        self.terminal_recovery.releases.due
    }

    /// Ends every owed release's wait now, as if its time had come.
    #[cfg(test)]
    pub(super) fn end_terminal_release_waits(&mut self) {
        let now = Instant::now();
        for backoff in self.terminal_recovery.releases.backoff.values_mut() {
            backoff.next = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::terminal_close::tests::retry_close_fixture;
    use super::*;
    use crate::workspace_model::removal::TerminalCleanupAuthority;

    fn owed(app: &Cagents, card: CardId) -> Option<&ReleasingTerminal> {
        app.durable
            .releasing_terminals
            .iter()
            .find(|release| release.card == card)
    }

    fn source(app: &Cagents, card: CardId) -> TerminalSession {
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            unreachable!();
        };
        session.clone()
    }

    /// An ended terminal pane whose Close won't ask, its release under way.
    fn releasing_ended_pane() -> (Cagents, CardId, TerminalSession) {
        let (mut app, card) = retry_close_fixture();
        app.settings.confirm_terminal_close = false;
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let session = source(&app, card);
        drop(app.update(Message::CloseCard(card)));
        assert_eq!(app.terminal_close_state.completed_release, Some(card));
        (app, card, session)
    }

    fn release_fails(app: &mut Cagents, card: CardId, session: &TerminalSession) {
        drop(app.update(Message::CompletedTerminalClosed {
            card,
            session: Box::new(session.clone()),
            allow_active: true,
            result: Err("the daemon went away".into()),
        }));
    }

    /// A window that can never prove its terminal gone, as a session's own
    /// window, or any window one on another computer, keeps the pane and
    /// says why, rather than owe a release it could never make.
    #[test]
    fn a_window_that_cant_prove_a_terminal_gone_keeps_its_pane() {
        for reason in [
            super::super::daemon_recovery::CANT_PROVE_HERE,
            super::super::daemon_recovery::OTHER_DEVICE_PROOF,
        ] {
            let (mut app, card, session) = releasing_ended_pane();
            let proof = crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("host"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("incarnation"),
            };
            drop(app.update(Message::CompletedTerminalClosed {
                card,
                session: Box::new(session),
                allow_active: true,
                result: Ok(Box::new(
                    super::super::terminal_close::CompletedCloseOutcome::Kept {
                        proof,
                        kept: reason.into(),
                    },
                )),
            }));
            assert!(app.card_state(card).unwrap().existence.is_open());
            assert!(!app.terminal_recovery.releases.staged.contains_key(&card));
            assert!(owed(&app, card).is_none());
            let expected = format!("{}: {reason}", app.notice_pane_name(card).unwrap());
            let said = |message: &str| message == expected;
            assert!(app.notice_stands(NoticeKey::CloseKept(card)));
            assert!(
                app.status
                    .as_ref()
                    .is_some_and(|notice| said(&notice.message))
                    || app
                        .notices
                        .recent()
                        .any(|entry| said(&entry.notice.message)),
                "it names the pane and says why it stays"
            );
        }
    }

    /// A release is asked only of the device its pane was on, which it
    /// keeps once the pane is gone, and is asked for at once when that
    /// device answers again, while releases owed to others keep their waits.
    #[test]
    fn a_release_follows_its_pane_s_device_once_the_pane_is_gone() {
        let (mut app, card, session) = releasing_ended_pane();
        let away = super::super::device_keys::away();
        super::super::device_keys::place_card_on(&mut app, card, away);
        release_fails(&mut app, card, &session);
        drop(app.update(Message::CommitClose(card)));
        let release = owed(&app, card).unwrap().clone();
        assert!(
            !app.card_state(card)
                .is_some_and(|state| state.existence.is_open())
        );
        assert_eq!(release_device(&release), away);
        assert_eq!(
            crate::device::registry().resolve(release_device(&release)),
            Err(crate::device::DeviceUnavailable(away))
        );

        let mut primary = release.clone();
        primary.card = CardId::new();
        primary.device = None;
        assert_eq!(release_device(&primary), DeviceKey::Primary);
        Arc::make_mut(&mut app.durable)
            .releasing_terminals
            .push(primary.clone());
        let later = Backoff {
            failures: 3,
            next: Instant::now() + LONGEST_WAIT,
        };
        app.terminal_recovery.releases.in_flight = None;
        app.terminal_recovery.releases.backoff.insert(card, later);
        app.terminal_recovery
            .releases
            .backoff
            .insert(primary.card, later);
        drop(
            app.update(Message::DeviceHealth(std::sync::Arc::new(
                [(away, crate::daemon_health::State::Responsive)]
                    .into_iter()
                    .collect(),
            ))),
        );
        assert!(!app.terminal_recovery.releases.backoff.contains_key(&card));
        assert_eq!(
            app.terminal_recovery.releases.backoff.get(&primary.card),
            Some(&later)
        );
        assert_eq!(
            app.terminal_recovery.releases.in_flight,
            Some(card),
            "asked at once"
        );
    }

    /// A release this window can never make, as a session's own window
    /// can't prove a terminal gone, is dropped rather than retried forever,
    /// and the person is told where to check the terminal.
    #[test]
    fn a_release_this_window_can_never_make_is_dropped_and_said() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        drop(app.update(Message::CommitClose(card)));
        assert!(owed(&app, card).is_some());
        app.notices.entries.clear();
        app.terminal_recovery.releases.in_flight = Some(card);
        drop(app.terminal_released(
            card,
            session.id,
            ReleaseOutcome::Unprovable(super::super::daemon_recovery::Unprovable::Here),
        ));
        assert!(owed(&app, card).is_none(), "not owed forever");
        assert!(app.terminal_recovery.releases.backoff.is_empty());
        let notices: Vec<_> = app
            .notices
            .recent()
            .map(|entry| entry.notice.message.to_string())
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].starts_with("This window can't confirm that the terminal of"),
            "{notices:?}"
        );
    }

    /// A failed release is described by what it does: one that stops a
    /// running terminal says it couldn't stop it, and one that only checks
    /// whether its terminal has ended, or cleans up an ended one, says it
    /// couldn't finish cleaning up.
    #[test]
    fn a_failure_notice_says_stop_only_for_a_release_that_stops() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        drop(app.update(Message::CommitClose(card)));
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("host"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        };
        let mut said = |probe_only: Option<bool>, leaves: bool| {
            for release in &mut Arc::make_mut(&mut app.durable).releasing_terminals {
                release.proof = probe_only.map(|_| proof.clone());
                release.probe_only = probe_only.unwrap_or(false);
                release.leave = if leaves {
                    vec![crate::upgrade::UnreadableProcess::fixture(
                        7,
                        70,
                        "ssh-agent",
                    )]
                } else {
                    Vec::new()
                };
            }
            app.notices.entries.clear();
            app.terminal_recovery.releases.reported = [card].into();
            app.report_release_failures();
            let notices: Vec<_> = app
                .notices
                .recent()
                .map(|entry| entry.notice.message.to_string())
                .collect();
            assert_eq!(notices.len(), 1);
            notices[0].clone()
        };
        assert!(said(Some(false), false).starts_with("Cagents couldn't stop "));
        assert!(said(Some(true), false).starts_with("Cagents couldn't finish cleaning up "));
        assert!(said(None, false).starts_with("Cagents couldn't finish cleaning up "));
        // Nor does one beside processes the person chose to leave running.
        assert!(said(Some(false), true).starts_with("Cagents couldn't finish cleaning up "));
    }

    /// A release that fails as the pane closes doesn't keep the pane: it
    /// closes at once, and the window owes the release in its saved state,
    /// asking again until the daemon releases the terminal.
    #[test]
    fn a_failed_release_is_owed_until_the_daemon_releases_it() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        assert!(app.terminal_recovery.releases.staged.contains_key(&card));
        assert!(
            owed(&app, card).is_none(),
            "not owed before the pane is gone"
        );
        let saves = super::super::terminal_output_tests::persists();
        drop(app.update(Message::CommitClose(card)));
        assert!(
            super::super::terminal_output_tests::persists() > saves,
            "saved as the pane closes"
        );
        assert!(!app.card_state(card).unwrap().existence.is_open());
        assert!(app.terminal_recovery.releases.staged.is_empty());
        let release = owed(&app, card).expect("its release is owed").clone();
        assert_eq!(release.source, session);
        assert_eq!(release.proof, None);
        assert_eq!(release.authority, Some(TerminalCleanupAuthority::Local));
        assert!(release.allow_active);
        assert!(app.terminal_releases_owed(), "the wake watch waits on it");
        // Saved with the workspace, so a restart still pays it.
        let saved: crate::model::WorkspaceState =
            serde_json::from_value(serde_json::to_value(&*app.durable).unwrap()).unwrap();
        assert_eq!(saved.releasing_terminals, vec![release]);
        // Its close asked for it just now, so the next ask waits a minute.
        assert_eq!(app.terminal_recovery.releases.in_flight, None);
        let due = app
            .terminal_recovery
            .releases
            .due
            .expect("asked again later");
        assert_eq!(app.terminal_recovery.releases.backoff[&card].failures, 1);
        assert_eq!(app.terminal_recovery.releases.backoff[&card].next, due);

        // Asked again once the wait is over, it isn't released yet: it stays
        // owed, and waits twice as long.
        app.terminal_recovery
            .releases
            .backoff
            .get_mut(&card)
            .unwrap()
            .next = Instant::now();
        drop(app.terminal_release_due(due));
        assert_eq!(app.terminal_recovery.releases.in_flight, Some(card));
        assert!(app.terminal_recovery.releases.due.is_none());
        let asked = Instant::now();
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: session.id,
            outcome: ReleaseOutcome::still_active(),
        }));
        assert!(owed(&app, card).is_some(), "NotYet keeps it");
        assert_eq!(app.terminal_recovery.releases.in_flight, None);
        let again = app
            .terminal_recovery
            .releases
            .due
            .expect("a retry is armed");
        assert_eq!(app.terminal_recovery.releases.backoff[&card].failures, 2);
        assert!(again >= asked + release_wait(2));
        assert!(
            app.notices.entries.is_empty(),
            "a terminal still running waits quietly"
        );
        // A timer a later arming replaced does nothing.
        drop(app.terminal_release_due(again - Duration::from_secs(1)));
        assert_eq!(app.terminal_recovery.releases.in_flight, None);
        // Nor does a timer that fires before the wait is over.
        app.terminal_recovery.releases.due = Some(asked);
        drop(app.terminal_release_due(asked));
        assert_eq!(app.terminal_recovery.releases.in_flight, None);
        assert_eq!(
            app.terminal_recovery.releases.due,
            Some(again),
            "set for the wait's end"
        );

        // The daemon answering again asks at once, the wait starting over.
        drop(app.release_owed_terminals());
        assert_eq!(app.terminal_recovery.releases.in_flight, Some(card));
        assert!(app.terminal_recovery.releases.backoff.is_empty());
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: session.id,
            outcome: ReleaseOutcome::daemon_away("the daemon can't be reached".into()),
        }));
        assert_eq!(app.terminal_recovery.releases.backoff[&card].failures, 1);
        assert!(
            app.notices.entries.is_empty(),
            "the daemon being away is said by its own status, not again here"
        );
        app.terminal_recovery
            .releases
            .backoff
            .get_mut(&card)
            .unwrap()
            .next = Instant::now();
        let again = app.terminal_recovery.releases.due.unwrap();
        drop(app.terminal_release_due(again));
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: session.id,
            outcome: ReleaseOutcome::failed("the daemon refused it".into()),
        }));
        assert_eq!(
            app.notices.entries.len(),
            1,
            "a release failing for another reason is said"
        );
        app.terminal_recovery
            .releases
            .backoff
            .get_mut(&card)
            .unwrap()
            .next = Instant::now();
        let again = app.terminal_recovery.releases.due.unwrap();
        drop(app.terminal_release_due(again));
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: session.id,
            outcome: ReleaseOutcome::failed("the daemon refused it".into()),
        }));
        assert_eq!(app.notices.entries.len(), 1, "once");
        app.notices.entries.clear();
        app.terminal_recovery
            .releases
            .backoff
            .get_mut(&card)
            .unwrap()
            .next = Instant::now();
        let again = app.terminal_recovery.releases.due.unwrap();

        // A release for a terminal it doesn't owe changes nothing.
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: TerminalId::new(),
            outcome: ReleaseOutcome::Released(None),
        }));
        assert!(owed(&app, card).is_some());

        drop(app.terminal_release_due(again));
        assert_eq!(app.terminal_recovery.releases.in_flight, Some(card));
        let saves = super::super::terminal_output_tests::persists();
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: session.id,
            outcome: ReleaseOutcome::Released(None),
        }));
        assert!(
            super::super::terminal_output_tests::persists() > saves,
            "paid, and saved so"
        );
        assert!(app.terminal_recovery.releases.backoff.is_empty());
        assert!(app.terminal_recovery.releases.reported.is_empty());
        assert!(owed(&app, card).is_none(), "released, it is owed no more");
        assert!(!app.terminal_releases_owed());
        assert_eq!(app.terminal_recovery.releases.in_flight, None);
        assert_eq!(
            app.terminal_recovery.releases.due, None,
            "nothing is left to ask"
        );
        assert!(app.notices.entries.is_empty(), "a release paid is not news");
    }

    /// A release that keeps failing waits a minute, then twice as long each
    /// time, up to a quarter of an hour.
    #[test]
    fn a_failing_release_waits_longer_each_time_up_to_a_quarter_hour() {
        let minutes = (1..=8)
            .map(|failures| release_wait(failures).as_secs() / 60)
            .collect::<Vec<_>>();
        assert_eq!(minutes, [1, 2, 4, 8, 15, 15, 15, 15]);
        assert_eq!(release_wait(u32::MAX), Duration::from_secs(15 * 60));
    }

    /// Each release waits on its own schedule: one that keeps failing
    /// doesn't hold back another that is due.
    #[test]
    fn each_owed_release_waits_on_its_own_schedule() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        drop(app.update(Message::CommitClose(card)));
        let mut second = owed(&app, card).unwrap().clone();
        second.card = CardId::new();
        second.source.id = TerminalId::new();
        Arc::make_mut(&mut app.durable)
            .releasing_terminals
            .push(second.clone());
        app.terminal_recovery.releases.backoff.insert(
            card,
            Backoff {
                failures: 4,
                next: Instant::now() + release_wait(4),
            },
        );
        drop(app.next_terminal_release());
        assert_eq!(
            app.terminal_recovery.releases.in_flight,
            Some(second.card),
            "the one whose wait is over goes; the other keeps waiting"
        );
    }

    /// Releases failing together, as while the daemon is away, are told
    /// of in one notice, which goes once every one of them is made.
    #[test]
    fn releases_failing_together_are_one_notice_until_made() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        drop(app.update(Message::CommitClose(card)));
        let mut second = owed(&app, card).unwrap().clone();
        second.card = CardId::new();
        second.source.id = TerminalId::new();
        Arc::make_mut(&mut app.durable)
            .releasing_terminals
            .push(second.clone());
        app.notices.entries.clear();
        let fail = |app: &mut Cagents, card: CardId, terminal: TerminalId| {
            app.terminal_recovery.releases.in_flight = Some(card);
            drop(app.terminal_released(
                card,
                terminal,
                ReleaseOutcome::failed("the daemon refused it".into()),
            ));
        };
        fail(&mut app, card, session.id);
        fail(&mut app, second.card, second.source.id);
        let notices: Vec<_> = app
            .notices
            .recent()
            .map(|entry| entry.notice.message.to_string())
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("2 closed panes"), "{notices:?}");

        let made = |app: &mut Cagents, card: CardId, terminal: TerminalId| {
            app.terminal_recovery.releases.in_flight = Some(card);
            drop(app.terminal_released(card, terminal, ReleaseOutcome::Released(None)));
        };
        // One only waiting on what still runs, the notice tells of the
        // other alone, and of both again once it fails again.
        app.terminal_recovery.releases.in_flight = Some(card);
        drop(app.terminal_released(card, session.id, ReleaseOutcome::still_active()));
        let notices: Vec<_> = app
            .notices
            .recent()
            .map(|entry| entry.notice.message.to_string())
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(!notices[0].contains("closed panes"), "{notices:?}");
        fail(&mut app, card, session.id);
        assert!(
            app.notices
                .recent()
                .any(|entry| entry.notice.message.contains("2 closed panes"))
        );
        // One made, the notice tells of the one left, not of two.
        made(&mut app, card, session.id);
        let notices: Vec<_> = app
            .notices
            .recent()
            .map(|entry| entry.notice.message.to_string())
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].starts_with("Cagents couldn't finish cleaning up a closed pane's terminal"),
            "{notices:?}"
        );
        made(&mut app, second.card, second.source.id);
        assert!(app.durable.releasing_terminals.is_empty());
        assert_eq!(app.notices.recent().count(), 0, "made, so it goes");
    }

    /// The window opening, the daemon answering again and the computer
    /// waking each ask for an owed release at once, however long its wait
    /// had grown, and start its wait over.
    #[test]
    fn opening_the_daemon_answering_and_waking_ask_at_once() {
        let triggers: [(&str, fn(&mut Cagents)); 3] = [
            ("the window opening", |app| {
                let window = cosmic::iced::window::Id::unique();
                app.core.set_main_window_id(Some(window));
                drop(app.update(Message::StartupWindowOpened(window)));
            }),
            ("the daemon answering again", |app| {
                drop(app.update(Message::DaemonHealth(
                    crate::daemon_health::State::Unreachable {
                        since: std::time::SystemTime::now(),
                    },
                )));
                drop(app.update(Message::DaemonHealth(
                    crate::daemon_health::State::Responsive,
                )));
            }),
            ("the computer waking", |app| {
                drop(app.update(Message::ComputerWoke(Duration::from_secs(3600))));
            }),
        ];
        for (trigger, fire) in triggers {
            let (mut app, card, session) = releasing_ended_pane();
            release_fails(&mut app, card, &session);
            drop(app.update(Message::CommitClose(card)));
            app.terminal_recovery.releases.backoff.insert(
                card,
                Backoff {
                    failures: 6,
                    next: Instant::now() + release_wait(6),
                },
            );
            fire(&mut app);
            assert_eq!(
                app.terminal_recovery.releases.in_flight,
                Some(card),
                "{trigger} asks at once"
            );
            assert!(
                !app.terminal_recovery.releases.backoff.contains_key(&card),
                "{trigger} starts the wait over"
            );
        }
    }

    /// One release goes at a time: a pass started while one is in flight
    /// sends nothing more.
    #[test]
    fn owed_releases_are_asked_for_one_at_a_time() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        drop(app.update(Message::CommitClose(card)));
        let mut second = owed(&app, card).unwrap().clone();
        second.card = CardId::new();
        second.source.id = TerminalId::new();
        Arc::make_mut(&mut app.durable)
            .releasing_terminals
            .push(second.clone());
        drop(app.release_owed_terminals());
        assert_eq!(app.terminal_recovery.releases.in_flight, Some(card));
        drop(app.release_owed_terminals());
        assert_eq!(
            app.terminal_recovery.releases.in_flight,
            Some(card),
            "nothing else goes"
        );
        drop(app.update(Message::TerminalReleased {
            card,
            terminal: session.id,
            outcome: ReleaseOutcome::still_active(),
        }));
        assert_eq!(
            app.terminal_recovery.releases.in_flight,
            Some(second.card),
            "the next one goes once the first has answered"
        );
    }

    /// A removal given up owes nothing: the release its close staged goes
    /// with it, and the pane is back as it was.
    #[test]
    fn abandoning_a_removal_drops_its_staged_release() {
        let (mut app, card, session) = releasing_ended_pane();
        release_fails(&mut app, card, &session);
        assert!(app.terminal_recovery.releases.staged.contains_key(&card));
        app.abandon_removal(card);
        assert!(app.terminal_recovery.releases.staged.is_empty());
        assert!(!app.closes_here_only(card));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.workspace.card(card).is_some());
        assert!(owed(&app, card).is_none());
        assert!(!app.terminal_releases_owed());
    }

    /// A restored ended terminal whose views have not answered yet.
    fn restored_ended_terminal() -> (Cagents, CardId) {
        let (mut app, card) = retry_close_fixture();
        app.retire_ended_terminal(card, 0, None, false);
        app.cards.insert(card, CardRuntime::Completed);
        let identity = uuid::Uuid::new_v4();
        app.workspace_model.identity = identity;
        Arc::make_mut(&mut app.durable).workspace_model_identity = Some(identity);
        app.shared_views = super::super::shared_views::State::for_workspace(&app.durable);
        (app, card)
    }

    /// A shared capture that can't be made no longer refuses Close. Once
    /// the views have answered, a pane none of them lists closes as this
    /// window's own, so its terminal is released as it closes.
    #[test]
    fn a_refused_capture_of_an_unlisted_pane_closes_as_local() {
        let (mut app, card) = restored_ended_terminal();
        drop(app.release_held_terminals());
        assert!(!app.listed_in_registry(card));
        assert!(app.close_despite_refused_capture(card, true));
        assert!(!app.closes_here_only(card));
        assert!(matches!(app.shared_views.removals.get(&card), Some(None)));
        assert_eq!(
            app.terminal_cleanup_authority(card),
            TerminalCleanupAuthority::Local
        );
        assert!(app.terminal_recovery.releases.staged.is_empty());
    }

    /// Before the views have answered, an ended terminal closes here, its
    /// release waiting for them; a running one, which Close would have to
    /// stop, waits for them too, and its pane stays.
    #[test]
    fn a_refused_capture_before_the_views_answer_closes_only_an_ended_terminal() {
        let (mut app, card) = restored_ended_terminal();
        assert!(app.shared_views.held_ended.contains(&card));
        assert!(app.close_despite_refused_capture(card, true));
        assert!(app.closes_here_only(card));
        let staged = app
            .terminal_recovery
            .releases
            .staged
            .get(&card)
            .expect("staged");
        assert_eq!(staged.authority, None, "decided once the views answer");
        assert_eq!(staged.source, source(&app, card));
        assert!(staged.allow_active);

        // Close may end only what it may: with the question about running
        // terminals on, the release asks the daemon to end nothing that
        // still runs for the terminal.
        let (mut app, card) = restored_ended_terminal();
        assert!(app.close_despite_refused_capture(card, false));
        let staged = app
            .terminal_recovery
            .releases
            .staged
            .get(&card)
            .expect("staged");
        assert!(!staged.allow_active);

        // A restored window whose registry hasn't answered yet.
        let (mut app, card) = retry_close_fixture();
        Arc::make_mut(&mut app.durable).workspace_model_identity = Some(uuid::Uuid::new_v4());
        app.workspace_model.identity = crate::workspace_model::NO_REGISTRY;
        app.shared_views = super::super::shared_views::State::for_workspace(&app.durable);
        assert!(app.shared_views_startup_hold().is_some());
        assert!(!app.close_despite_refused_capture(card, true));
        assert!(!app.closes_here_only(card));
        assert!(app.terminal_recovery.releases.staged.is_empty());
    }
}
