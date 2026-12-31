//! One handle for a daemon-local actor or its authenticated retained owner.
use super::retained_actor::journal::OutboxEntry;
use super::retained_actor::transport::{
    ActorIdentity, RemoteActor, RetirementUnconfirmed, WeakRemote,
};
use super::{
    CourierEntry, IdleCloseOutcome, LocalHandle, LocalWorkers, Rejection, Store, TitleUnavailable,
    TurnState, Update, UpdateReadiness, UpgradeRestoreQueueBudget,
};
use crate::chat::{
    self, Command, Snapshot,
    protocol::{Adapter, ProcessSpec, Step},
};
use std::{collections::BTreeMap, sync::Arc};
/// Local proxy state for inputs submitted by this daemon to a retained helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalInputStatus {
    /// No local input is pending or uncertain on this proxy.
    Clear,
    /// An input from this proxy is still in flight, pending acknowledgement,
    /// or actively retransmitting/settling.
    InFlight,
    /// An uncertain input became unresolvable (`unsettleable` and no longer
    /// retransmitting), so this proxy cannot safely submit new inputs.
    Unsettleable,
}

#[derive(Clone)]
pub struct Handle(Owner);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderState {
    Running,
    Retiring,
    Parked,
    Exited,
}

/// Live lifecycle flags observed on an attached retained actor's resident state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetainedLiveState {
    pub installed: bool,
    pub owns_work: bool,
    pub completed: bool,
    pub closing: bool,
    pub exited: bool,
}

impl RetainedLiveState {
    /// Whether the provider still owns live work and has neither completed nor
    /// begun closing.
    pub fn is_live_work(self) -> bool {
        self.owns_work && !self.completed && !self.closing && !self.exited
    }

    /// Whether the actor is installed and still owns live work.
    pub fn is_live_installed(self) -> bool {
        self.installed && self.is_live_work()
    }
}

/// The observed parent turn on one exact actor, used by delayed interrupts.
pub struct InteractiveTurn {
    actor: Handle,
    generation: u64,
}

/// Why a read of the conversation or its changed files failed.
#[derive(Debug)]
pub struct ReadFailure {
    pub message: String,
    /// Whether the conversation's owner was alive when the read failed, so
    /// reading again can succeed. For the transcript the owner then asks the
    /// reader to.
    pub transient: bool,
}
impl From<String> for ReadFailure {
    /// A refusal, which reading again would repeat.
    fn from(message: String) -> Self {
        Self {
            message,
            transient: false,
        }
    }
}
#[derive(Clone)]
enum Owner {
    Local(LocalHandle),
    Remote(RemoteActor),
}
/// A status receipt must not extend the lifetime of a provider attachment.
pub struct CompactionOwner(WeakOwner);

enum WeakOwner {
    Local(std::sync::Weak<super::Inner>),
    Remote(WeakRemote),
}

impl CompactionOwner {
    pub fn upgrade(&self) -> Option<Handle> {
        match &self.0 {
            WeakOwner::Local(local) => local
                .upgrade()
                .map(|inner| Handle(Owner::Local(LocalHandle(inner)))),
            WeakOwner::Remote(remote) => {
                remote.upgrade().map(|remote| Handle(Owner::Remote(remote)))
            }
        }
    }
}

/// Outcome observed after a fixture proxy has admitted an exact envelope.
#[cfg(any(test, feature = "test-support"))]
pub enum RetainedInputOutcome {
    Acknowledged(Result<(), String>),
    Unknown(String),
    Unavailable,
    Disconnected,
}

impl Handle {
    /// A real remote proxy with no external provider or helper. The returned
    /// responder waits for actual production admission before settling it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_retained_input() -> (
        Self,
        impl FnOnce(RetainedInputOutcome) -> u64 + Send + 'static,
    ) {
        let remote = RemoteActor::mailbox_input_fixture();
        let responder = remote.clone();
        (Self(Owner::Remote(remote)), move |outcome| {
            responder.settle_input_fixture(outcome)
        })
    }
    /// A retained attachment for `source` whose helper is a script the test
    /// edits; see [`ScriptedHelper`](super::retained_actor::transport::scripted_helper::ScriptedHelper).
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_scripted(
        source: &crate::chat::Session,
        scope: Result<crate::account::scope::LaunchAccountScope, String>,
    ) -> (
        Self,
        super::retained_actor::transport::scripted_helper::ScriptedHelper,
    ) {
        Self::fixture_scripted_notifying(source, scope, |_| {})
    }
    /// [`Self::fixture_scripted`], telling `notify` of what each read of the
    /// helper changed, as a live attachment does.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_scripted_notifying(
        source: &crate::chat::Session,
        scope: Result<crate::account::scope::LaunchAccountScope, String>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> (
        Self,
        super::retained_actor::transport::scripted_helper::ScriptedHelper,
    ) {
        let (remote, helper) =
            super::retained_actor::transport::scripted_helper::ScriptedHelper::start(
                source,
                scope,
                std::sync::Arc::new(notify),
            );
        (Self(Owner::Remote(remote)), helper)
    }
    /// Reattaches a fresh proxy to an existing surviving
    /// [`ScriptedHelper`](super::retained_actor::transport::scripted_helper::ScriptedHelper),
    /// preserving its `actor_instance` as after a daemon restart.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_scripted_reattach(
        helper: &super::retained_actor::transport::scripted_helper::ScriptedHelper,
        source: &crate::chat::Session,
        scope: Result<crate::account::scope::LaunchAccountScope, String>,
    ) -> Self {
        Self(Owner::Remote(helper.reattach(source, scope)))
    }
    /// A retained attachment whose proxy already recorded a terminal failure.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_failed_remote() -> Self {
        Self(Owner::Remote(RemoteActor::completed_failure_fixture()))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_ended_remote() -> Self {
        Self(Owner::Remote(RemoteActor::completed_waiting_fixture()))
    }
    /// A retained attachment whose helper ended with its readers' window at
    /// `last`, having published `newest` beside it unless it predates that.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_ended_showing(last: Snapshot, newest: Option<Snapshot>) -> Self {
        Self(Owner::Remote(RemoteActor::ended_showing_fixture(
            last, newest,
        )))
    }
    /// The chat a retained fixture holds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_chat(&self) -> crate::model::TerminalId {
        match &self.0 {
            Owner::Remote(remote) => remote.chat_fixture(),
            Owner::Local(_) => panic!("the chat fixture requires a retained actor"),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_waiting_remote() -> Self {
        Self(Owner::Remote(RemoteActor::open_waiting_fixture()))
    }
    /// [`Self::fixture_waiting_remote`] on `requests`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_asking_remote(requests: Vec<chat::Request>) -> Self {
        Self(Owner::Remote(RemoteActor::asking_fixture(requests)))
    }
    /// [`Self::fixture_asking_remote`] with first-observed request timestamps.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_asking_remote_at(
        requests: Vec<chat::Request>,
        request_asked_at: BTreeMap<String, u64>,
    ) -> Self {
        Self(Owner::Remote(RemoteActor::asking_at_fixture(
            requests,
            request_asked_at,
        )))
    }
    /// Model the provider naming its conversation after it started, as a new
    /// one does.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_publish_session(&self, session: String) {
        match &self.0 {
            Owner::Remote(remote) => remote.publish_session_fixture(session),
            Owner::Local(_) => panic!("session publication fixture requires a retained actor"),
        }
    }
    /// Model the provider confirming its conversation after this attachment.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_confirm_session(&self, session: String) {
        match &self.0 {
            Owner::Remote(remote) => remote.confirm_session_fixture(session),
            Owner::Local(_) => panic!("session confirmation fixture requires a retained actor"),
        }
    }
    /// Same retained actor identity, distinct proxy attachment allocations.
    /// Neither fixture has a live helper or permits real provider operations.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_remote_attachment_pair() -> (Self, Self) {
        let first = Self(Owner::Remote(RemoteActor::fixture()));
        let second = first.fixture_distinct_remote_attachment();
        (first, second)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_distinct_remote_attachment(&self) -> Self {
        match &self.0 {
            Owner::Remote(remote) => Self(Owner::Remote(remote.distinct_attachment_fixture())),
            Owner::Local(_) => panic!("attachment fixture requires a retained actor"),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn take_pending_visibility_fixture(&self) -> Option<bool> {
        match &self.0 {
            Owner::Remote(remote) => remote.take_pending_visibility_fixture(),
            Owner::Local(_) => panic!("visibility fixture requires a retained actor"),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn local_command_queue_is_empty(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.0.commands.is_empty(),
            Owner::Remote(_) => panic!("courier barrier fixture requires a local actor"),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn local_command_queue_len(&self) -> usize {
        match &self.0 {
            Owner::Local(local) => local.0.commands.len(),
            Owner::Remote(_) => panic!("courier barrier fixture requires a local actor"),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn start(
        spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        session_id: Option<String>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        LocalHandle::start(spec, adapter, initial, store, session_id, notify)
            .map(|local| Self(Owner::Local(local)))
    }
    pub fn start_owned(
        workers: &LocalWorkers,
        spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        source: chat::Session,
        recovery_environment: BTreeMap<String, String>,
        upgrade_queue_budget: Option<UpgradeRestoreQueueBudget>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        LocalHandle::start_owned(
            workers,
            spec,
            adapter,
            initial,
            store,
            source,
            recovery_environment,
            upgrade_queue_budget,
            notify,
        )
        .map(|local| Self(Owner::Local(local)))
    }
    pub fn start_adopted(
        workers: &LocalWorkers,
        spec: ProcessSpec,
        adapter: Box<dyn Adapter>,
        initial: Step,
        store: Store,
        recovery: chat::native_holder::Recovery,
        holder: chat::native_holder::Holder,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        LocalHandle::start_adopted(
            workers, spec, adapter, initial, store, recovery, holder, notify,
        )
        .map(|local| Self(Owner::Local(local)))
    }
    pub fn start_remote_owned(
        spec: ProcessSpec,
        source: chat::Session,
        prepared: chat::protocol::Prepared,
        recovery_environment: BTreeMap<String, String>,
        opening: Vec<chat::Item>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        RemoteActor::spawn(
            spec,
            source,
            prepared,
            recovery_environment,
            opening,
            notify,
        )
        .map(|remote| Self(Owner::Remote(remote)))
    }
    pub fn adopt_remote(
        record: &crate::daemon::holder_registry::Record,
        source: chat::Session,
        proof: crate::model::HostSessionProof,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        RemoteActor::adopt(record, source, proof, notify).map(|remote| Self(Owner::Remote(remote)))
    }
    pub fn adopt_remote_for_close(
        record: &crate::daemon::holder_registry::Record,
        source: chat::Session,
        proof: crate::model::HostSessionProof,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        RemoteActor::adopt_for_close(record, source, proof, notify)
            .map(|remote| Self(Owner::Remote(remote)))
    }
    /// Recognize older inline frames the helper projects as plain text.
    pub fn open_retained_mailbox(
        &self,
        recognizer: Arc<crate::agent_execution::mailbox::Recognizer>,
    ) {
        if let Owner::Remote(remote) = &self.0 {
            remote.open_mailbox_frames(recognizer);
        }
    }
    /// Whether a retained helper in another process keeps this conversation,
    /// so its state here is a cache [`Self::refresh_retained_state`] renews.
    pub fn is_remote(&self) -> bool {
        matches!(&self.0, Owner::Remote(_))
    }
    pub fn is_close_only(&self) -> bool {
        matches!(&self.0, Owner::Remote(remote) if remote.is_close_only())
    }
    pub fn inspect_remote(
        record: &crate::daemon::holder_registry::Record,
        proof: crate::model::HostSessionProof,
    ) -> Result<super::retained_actor::transport::ActorInspection, String> {
        RemoteActor::inspect(record, proof)
    }
    pub fn inspect_remote_until(
        record: &crate::daemon::holder_registry::Record,
        proof: crate::model::HostSessionProof,
        deadline: std::time::Instant,
    ) -> Result<super::retained_actor::transport::ActorInspection, String> {
        RemoteActor::inspect_until(record, proof, deadline)
    }
    pub fn retained_close_proved(
        &self,
        source: &chat::Session,
        proof: &crate::model::HostSessionProof,
    ) -> Result<bool, String> {
        match &self.0 {
            Owner::Remote(remote) => RemoteActor::close_proved(&remote.identity(), proof, source),
            Owner::Local(_) => Ok(false),
        }
    }
    pub fn inspect_retained_retirement(
        record: &crate::daemon::holder_registry::Record,
        proof: &crate::model::HostSessionProof,
    ) -> Result<super::RetirementInspection, String> {
        RemoteActor::inspect_retained_retirement(record, proof)
    }
    pub fn retire_dead_retained_discovery(
        record: &crate::daemon::holder_registry::Record,
        proof: &crate::model::HostSessionProof,
    ) -> Result<bool, String> {
        RemoteActor::retire_dead_discovery(record, proof)
    }
    pub fn inspect_abandoned_actor(
        record: &crate::daemon::holder_registry::Record,
        proof: &crate::model::HostSessionProof,
    ) -> Result<bool, String> {
        RemoteActor::inspect_abandoned(record, proof)
    }
    /// [`Self::inspect_abandoned_actor`] for each of `records`, with one look
    /// at the running processes for all of them.
    pub fn inspect_abandoned_actors<'a>(
        records: impl IntoIterator<Item = &'a crate::daemon::holder_registry::Record>,
        proof: &crate::model::HostSessionProof,
    ) -> Vec<Result<bool, String>> {
        RemoteActor::inspect_each_abandoned(records, proof)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn retired_actor_receipt(
        record: &crate::daemon::holder_registry::Record,
        proof: &crate::model::HostSessionProof,
    ) -> Result<Option<super::retained_actor::transport::RetirementReceipt>, String> {
        RemoteActor::retired_actor_receipt(record, proof)
    }
    pub fn compact_retired_receipt(
        record: &crate::daemon::holder_registry::Record,
        proof: &crate::model::HostSessionProof,
    ) -> Result<u64, String> {
        RemoteActor::compact_retired_receipt(record, proof)
    }
    pub fn remove_retired_receipts(
        record: &crate::daemon::holder_registry::Record,
        proof: &crate::model::HostSessionProof,
    ) -> Result<u64, String> {
        RemoteActor::remove_retired_receipts(record, proof)
    }
    pub fn is_remote_record(record: &crate::daemon::holder_registry::Record) -> bool {
        RemoteActor::is_record(record)
    }
    pub fn wake_retained_outcomes(&self) {
        if let Owner::Remote(remote) = &self.0 {
            remote.wake_outcomes();
        }
    }
    /// See [`RemoteActor::uncommitted_outcomes`].
    pub fn uncommitted_outcomes(&self) -> Result<Vec<OutboxEntry>, String> {
        match &self.0 {
            Owner::Remote(remote) => remote.uncommitted_outcomes(),
            _ => Err("This actor has no retained outcome outbox".into()),
        }
    }
    pub fn retained_outcome_clock_until(
        &self,
        deadline: std::time::Instant,
    ) -> Result<(u64, u64), String> {
        let Owner::Remote(remote) = &self.0 else {
            return Err("This actor has no retained outcome outbox".into());
        };
        remote.outcome_clock_until(deadline)
    }
    /// See [`RemoteActor::uncommitted_outcomes_until`].
    pub fn uncommitted_outcomes_until(
        &self,
        deadline: std::time::Instant,
    ) -> Result<Vec<OutboxEntry>, String> {
        match &self.0 {
            Owner::Remote(remote) => remote.uncommitted_outcomes_until(deadline),
            _ => Err("This actor has no retained outcome outbox".into()),
        }
    }
    pub fn recognize_retained_sources_until(
        &self,
        sources: &[chat::Session],
        deadline: std::time::Instant,
    ) -> Result<(), String> {
        match &self.0 {
            Owner::Remote(remote) => {
                remote.call_until("recognize_sources", serde_json::json!([sources]), deadline)
            }
            _ => Err("This actor has no retained source authority".into()),
        }
    }
    pub fn provider_process(&self) -> Option<crate::daemon::holder_registry::Process> {
        match &self.0 {
            Owner::Local(local) => local.provider_process(),
            Owner::Remote(remote) => remote.state().provider_process.clone(),
        }
    }
    pub fn hosts_live_native_provider(
        &self,
        provider: &crate::daemon::holder_registry::Process,
    ) -> bool {
        matches!(&self.0, Owner::Remote(remote) if remote.hosts_live_provider(provider))
    }
    /// The unique instance of a retained helper that outlives daemon restarts
    /// and deduplicates named inputs (`Once`), or `None` for daemon-local
    /// actors and legacy helpers that predate `takes_once`.
    pub fn surviving_once_actor(&self) -> Option<uuid::Uuid> {
        match &self.0 {
            Owner::Remote(remote) if remote.takes_once() => Some(remote.identity().instance),
            Owner::Local(_) | Owner::Remote(_) => None,
        }
    }
    pub fn actor_identity(&self) -> Option<ActorIdentity> {
        match &self.0 {
            Owner::Remote(remote) => Some(remote.identity()),
            _ => None,
        }
    }
    /// The source descriptor returned by the helper in its `attach` response.
    pub fn retained_attached_source(&self) -> Option<&chat::Session> {
        match &self.0 {
            Owner::Remote(remote) => Some(remote.attached_source()),
            Owner::Local(_) => None,
        }
    }
    /// Current lifecycle flags from the retained actor's resident state
    /// (initialized from `attach`'s `Attached.resident` and advanced monotonically).
    pub fn retained_live_state(&self) -> Option<RetainedLiveState> {
        match &self.0 {
            Owner::Remote(remote) => Some(remote.live_state()),
            Owner::Local(_) => None,
        }
    }
    pub fn commit_retained_outcomes(&self, through: u64) -> Result<(), String> {
        match &self.0 {
            Owner::Remote(remote) => remote.call("ack_outbox", serde_json::json!([through])),
            _ => Err("This actor has no remote outbox".into()),
        }
    }
    pub fn commit_retained_outcomes_until(
        &self,
        through: u64,
        deadline: std::time::Instant,
    ) -> Result<(), String> {
        match &self.0 {
            Owner::Remote(remote) => {
                remote.call_until("ack_outbox", serde_json::json!([through]), deadline)
            }
            _ => Err("This actor has no retained outcome outbox".into()),
        }
    }
    /// Status of inputs submitted by this daemon's local proxy to its helper.
    pub fn local_input_status(&self) -> LocalInputStatus {
        match &self.0 {
            Owner::Local(_) => LocalInputStatus::Clear,
            Owner::Remote(remote) => remote.local_input_status(),
        }
    }
    /// Marks the current uncertain input on this proxy as unresolvable
    /// (`unsettleable` with no retransmission), as when settling times out.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_stop_settling_uncertain_input(&self) {
        match &self.0 {
            Owner::Remote(remote) => remote.fixture_stop_settling_uncertain_input(),
            Owner::Local(_) => panic!("only a retained actor has an uncertain input fence"),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_retained_inputs(&self) -> Vec<super::retained_actor::journal::InputIdentity> {
        match &self.0 {
            Owner::Remote(remote) => remote.pending_inputs(),
            _ => Vec::new(),
        }
    }
    pub fn same_actor(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Owner::Local(a), Owner::Local(b)) => a.same_actor(b),
            (Owner::Remote(a), Owner::Remote(b)) => a.identity() == b.identity(),
            _ => false,
        }
    }
    /// Identity alone survives epoch changes; grants retain this exact proxy.
    pub fn same_attachment(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Owner::Local(a), Owner::Local(b)) => a.same_actor(b),
            (Owner::Remote(a), Owner::Remote(b)) => a.same_attachment(b),
            _ => false,
        }
    }
    pub fn resolve_retained_source(&self, source: &chat::Session) -> Result<chat::Session, String> {
        match &self.0 {
            Owner::Remote(remote) => remote.resolve_source(source),
            _ => Err("This actor has no retained source resolver".into()),
        }
    }
    pub fn command(&self, command: Command) -> Result<(), String> {
        self.try_command(command).map_err(String::from)
    }
    pub fn try_command(&self, command: Command) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.try_command(command),
            Owner::Remote(remote) => remote.submit(None, command),
        }
    }
    /// The person themselves chose `mode`, so never what an agent or the daemon
    /// asks for; see [`super::super::protocol::Adapter::mode_chosen_by_person`].
    pub fn choose_mode(&self, mode: String) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.choose_mode(mode),
            // Only providers that take a mode in mid-turn have one.
            Owner::Remote(remote) => remote.submit(None, Command::SetPermissionMode { mode }),
        }
    }
    /// As [`Self::try_command`], deduplicating under `name` on a surviving
    /// `takes_once` retained helper when `name` is provided.
    pub fn try_command_once(
        &self,
        command: Command,
        name: Option<String>,
    ) -> Result<(), Rejection> {
        match (&self.0, name) {
            (Owner::Remote(remote), Some(name)) => remote.submit_once(name, None, command),
            (Owner::Remote(remote), None) => remote.submit(None, command),
            (Owner::Local(local), _) => local.try_command(command),
        }
    }
    /// Delivers work through the daemon's ledger, which outlives this owner.
    /// The callback starts only on a fresh attempt and reports whether the
    /// work was accepted or may already have reached the provider.
    ///
    /// Returns once the provider has the work, which may be before it
    /// answers. A caller that settles the delivery `aside`, rather than here,
    /// is not kept waiting for an earlier sending's answer either.
    pub fn deliver<F: FnOnce(bool) + Send + 'static>(
        &self,
        deliveries: &Arc<super::Deliveries>,
        chat: crate::model::TerminalId,
        command: Command,
        key: chat::DeliveryKey,
        aside: bool,
        begin_work: impl FnOnce() -> Result<F, Rejection>,
    ) -> super::Delivery {
        match &self.0 {
            Owner::Local(local) => local.deliver(deliveries, chat, command, key, aside, begin_work),
            Owner::Remote(remote) => {
                remote.deliver(deliveries, chat, command, key, aside, begin_work)
            }
        }
    }
    /// Gives the courier's prompt to the conversation as `entry` says: to
    /// start its next turn, or steered into the running one. The actor
    /// checks again that the conversation takes it that way, and refuses it
    /// otherwise, so the courier knows how it arrived.
    pub fn try_courier_prompt(&self, text: String, entry: CourierEntry) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.try_courier_prompt(text, entry),
            Owner::Remote(remote) => remote.try_courier_prompt(text, entry),
        }
    }
    /// As [`Self::try_courier_prompt`], or [`Self::deliver_mailbox`] with
    /// `evidence`, but returns once the conversation has the prompt, or at
    /// the latest after `wait`: a steer's answer can come later, from its
    /// provider, and any answer can come after `wait`.
    ///
    /// `names` are those of the messages in it. Both live local actors and
    /// retained helpers that outlive the daemon take nothing twice under one
    /// name, and refuse all of it as [`ALREADY_TAKEN`](super::ALREADY_TAKEN).
    pub fn begin_courier_prompt(
        &self,
        text: String,
        entry: CourierEntry,
        evidence: Option<crate::agent_execution::mailbox::FrameEvidence>,
        names: Vec<String>,
        wait: std::time::Duration,
    ) -> Result<super::CourierAnswer, Rejection> {
        match &self.0 {
            Owner::Local(local) => local.begin_courier_prompt_named(text, entry, names, wait),
            Owner::Remote(remote) => {
                remote.begin_courier_prompt(text, entry, evidence, names, wait)
            }
        }
    }
    /// Which of `names` the conversation took in an earlier input and has
    /// not refused since. One it still decides about is not among them.
    pub fn already_taken(&self, names: &[String]) -> Result<Vec<String>, String> {
        match &self.0 {
            Owner::Local(local) => Ok(local.already_taken(names)),
            Owner::Remote(remote) => remote.already_taken(names),
        }
    }
    /// Returns `(taken, pending)` among `names`: `taken` are settled as taken
    /// or uncertain, while `pending` are still admitted and awaiting the
    /// provider's decision. Older helpers that predate the combined query fall
    /// back to `(already_taken(names), [])`.
    pub fn taken_and_pending(
        &self,
        names: &[String],
    ) -> Result<(Vec<String>, Vec<String>), String> {
        match &self.0 {
            Owner::Local(local) => Ok(local.taken_and_pending(names)),
            Owner::Remote(remote) => remote.taken_and_pending(names),
        }
    }
    /// Whether a retained helper tracks message names and answers
    /// [`Self::already_taken`].
    pub fn takes_once(&self) -> bool {
        self.surviving_once_actor().is_some()
    }
    pub fn accepts_mailbox_evidence(&self) -> bool {
        match &self.0 {
            Owner::Local(_) => true,
            Owner::Remote(remote) => remote.accepts_mailbox_evidence(),
        }
    }
    /// Whether the conversation shows the frame an agent's owner sends it as
    /// that session's message ([`crate::agent_execution::mailbox::owner_frame`]).
    pub fn accepts_owner_frames(&self) -> bool {
        match &self.0 {
            Owner::Local(_) => true,
            Owner::Remote(remote) => remote.accepts_owner_frames(),
        }
    }
    /// How to word that frame so that the conversation shows it as that.
    pub fn task_frame(&self) -> crate::agent_execution::mailbox::TaskFrame {
        use crate::agent_execution::mailbox::TaskFrame;
        match &self.0 {
            Owner::Local(_) => TaskFrame::Short,
            Owner::Remote(remote) if remote.accepts_task_frames() => TaskFrame::Short,
            Owner::Remote(_) => TaskFrame::Earlier,
        }
    }
    /// Whether the conversation shows what cagents itself sends it as a
    /// message from cagents ([`crate::agent_execution::mailbox::Party::cagents`]).
    pub fn accepts_cagents_frames(&self) -> bool {
        match &self.0 {
            Owner::Local(_) => true,
            Owner::Remote(remote) => remote.accepts_cagents_frames(),
        }
    }
    /// Whether the conversation shows a permission request it is given as a
    /// message ([`crate::agent_execution::mailbox::permission_frame`]).
    pub fn accepts_permission_frames(&self) -> bool {
        match &self.0 {
            Owner::Local(_) => true,
            Owner::Remote(remote) => remote.accepts_permission_frames(),
        }
    }
    /// Gives a recorded mailbox prompt to `run`, as the agent takes it.
    pub fn deliver_mailbox(
        &self,
        run: crate::model::RunId,
        text: String,
        evidence: crate::agent_execution::mailbox::FrameEvidence,
    ) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.command_for_run(run, mailbox_command(text)),
            Owner::Remote(remote) => remote.deliver_mailbox(run, text, evidence),
        }
    }
    /// As [`Self::deliver_mailbox`], deduplicating under `name` on a surviving
    /// `takes_once` retained helper when `name` is provided.
    pub fn deliver_mailbox_once(
        &self,
        run: crate::model::RunId,
        text: String,
        evidence: crate::agent_execution::mailbox::FrameEvidence,
        name: Option<String>,
    ) -> Result<(), Rejection> {
        match (&self.0, name) {
            (Owner::Remote(remote), Some(name)) => {
                remote.deliver_mailbox_once(name, run, text, evidence)
            }
            (Owner::Remote(remote), None) => remote.deliver_mailbox(run, text, evidence),
            (Owner::Local(local), _) => local.command_for_run(run, mailbox_command(text)),
        }
    }

    /// Compaction support once the provider has initialized. An older
    /// retained helper cannot accept the idle-checked command.
    pub fn compact_support(&self) -> Option<bool> {
        match &self.0 {
            Owner::Local(local) => local.compact_support(),
            Owner::Remote(remote) => {
                let state = remote.state();
                state.ready.then_some(state.compact.unwrap_or(false))
            }
        }
    }

    pub fn compaction_owner(&self) -> CompactionOwner {
        CompactionOwner(match &self.0 {
            Owner::Local(local) => WeakOwner::Local(Arc::downgrade(&local.0)),
            Owner::Remote(remote) => WeakOwner::Remote(remote.downgrade()),
        })
    }

    pub fn compaction_outcome(
        &self,
        request: uuid::Uuid,
    ) -> Result<Option<crate::agent_execution::CompactionOutcome>, String> {
        match &self.0 {
            Owner::Local(local) => Ok(local.compaction_outcome(request)),
            Owner::Remote(remote) => remote.compaction_outcome(request),
        }
    }

    /// Dispatches [`Command::SendQueuedNow`] only if the actor still holds its
    /// queue solely for a usage limit, failing with [`Rejection::Refused`] if a
    /// concurrent reader Stop upgraded the hold before dispatch.
    pub fn send_limit_held_queue_now(&self) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.send_limit_held_queue_now(),
            Owner::Remote(remote) => remote.send_limit_held_queue_now(),
        }
    }

    /// At the actor, recheck the same idle admission used for courier prompts.
    pub fn try_idle_compact(&self) -> Result<super::IdleCompaction, Rejection> {
        self.submit_idle_compact(None)
    }

    pub fn try_tracked_compaction(
        &self,
        request: uuid::Uuid,
    ) -> Result<super::IdleCompaction, Rejection> {
        self.submit_idle_compact(Some(request))
    }

    fn submit_idle_compact(
        &self,
        request: Option<uuid::Uuid>,
    ) -> Result<super::IdleCompaction, Rejection> {
        use super::{
            COMPACT_UNSUPPORTED, COMPACTION_PENDING, COURIER_BUSY, IdleCompaction, QueueRefusal,
        };
        use crate::chat::failure::delivery::{
            CROWDED_INPUT, RECONNECTING_INPUT, RETIRING_INPUT, UNCONFIRMED_INPUT,
            UNSETTLEABLE_INPUT, UNSETTLED_INPUT, UNSUPPORTED_INPUT,
        };
        match match &self.0 {
            Owner::Local(local) => local.try_idle_compact(request),
            Owner::Remote(remote) => remote.try_idle_compact(request),
        } {
            Ok(()) => Ok(IdleCompaction::Submitted),
            Err(Rejection::Refused(error)) if error == COURIER_BUSY => Ok(IdleCompaction::Busy),
            Err(Rejection::Refused(error))
                if matches!(error.as_str(), COMPACT_UNSUPPORTED | UNSUPPORTED_INPUT) =>
            {
                Ok(IdleCompaction::Unsupported)
            }
            Err(Rejection::Refused(error))
                if error == QueueRefusal::Full.message()
                    || matches!(
                        error.as_str(),
                        COMPACTION_PENDING
                            | CROWDED_INPUT
                            | RECONNECTING_INPUT
                            | RETIRING_INPUT
                            | UNCONFIRMED_INPUT
                            | UNSETTLEABLE_INPUT
                            | UNSETTLED_INPUT
                    ) =>
            {
                Ok(IdleCompaction::Retry)
            }
            Err(error) => Err(error),
        }
    }
    /// Exact source recognition is checked by the helper under this attachment epoch.
    pub fn recognize_retained_sources(&self, sources: &[chat::Session]) -> Result<(), String> {
        match &self.0 {
            Owner::Remote(remote) => remote.call("recognize_sources", serde_json::json!([sources])),
            Owner::Local(_) => Err("This actor has no retained source authority".into()),
        }
    }
    pub fn command_for_run(
        &self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.command_for_run(run, command),
            Owner::Remote(remote) => remote.submit(Some(run), command),
        }
    }
    /// As [`Self::command_for_run`], deduplicating under `name` on a surviving
    /// `takes_once` retained helper when `name` is provided.
    pub fn command_for_run_once(
        &self,
        run: crate::model::RunId,
        command: Command,
        name: Option<String>,
    ) -> Result<(), Rejection> {
        match (&self.0, name) {
            (Owner::Remote(remote), Some(name)) => remote.submit_once(name, Some(run), command),
            (Owner::Remote(remote), None) => remote.submit(Some(run), command),
            (Owner::Local(local), _) => local.command_for_run(run, command),
        }
    }
    pub fn close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: crate::daemon::owned_children::DetachedWork,
    ) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => local.close_if_idle_for_resume(generation, detached),
            Owner::Remote(remote) => remote.close_if_idle_for_resume(generation, detached),
        }
    }
    /// As [`Self::close_if_idle_for_resume`], returning [`IdleCloseOutcome`]
    /// so generation drift and transient unreadiness are distinguishable from
    /// busy refusals and close nothing. The caller may take a new snapshot and
    /// retry.
    pub fn try_close_if_idle_for_resume(
        &self,
        generation: u64,
        detached: crate::daemon::owned_children::DetachedWork,
    ) -> Result<IdleCloseOutcome, String> {
        match &self.0 {
            Owner::Local(local) => local.try_close_if_idle_for_resume(generation, detached),
            Owner::Remote(remote) => remote.try_close_if_idle_for_resume(generation, detached),
        }
    }
    /// As [`Self::try_close_if_idle_for_resume`], signaling that the caller is
    /// taking custody of any usage-limit-held queue to carry onto a successor.
    pub fn try_close_if_idle_for_resume_carrying_limit_queue(
        &self,
        generation: u64,
        detached: crate::daemon::owned_children::DetachedWork,
    ) -> Result<IdleCloseOutcome, String> {
        match &self.0 {
            Owner::Local(local) => {
                local.try_close_if_idle_for_resume_with(generation, detached, true)
            }
            Owner::Remote(remote) => {
                remote.try_close_if_idle_for_resume_carrying_limit_queue(generation, detached)
            }
        }
    }
    pub fn check_update_readiness(&self) -> Result<UpdateReadiness, String> {
        match &self.0 {
            Owner::Local(local) => local.check_update_readiness(),
            Owner::Remote(remote) => remote.call("readiness", serde_json::Value::Null),
        }
    }
    /// What a permission mode the person chose waits for, and what they can
    /// do about it, where that can take long: it keeps the conversation from
    /// closing, which a close only reports as [`IdleCloseOutcome::Changed`].
    /// `None` as well where that can't be learned, as from an older helper.
    pub fn mode_wait(&self) -> Option<String> {
        match &self.0 {
            Owner::Local(local) => local.mode_wait(),
            Owner::Remote(remote) => remote.call("mode_wait", serde_json::Value::Null),
        }
        .unwrap_or_default()
    }
    /// Stops `run`'s turn as the daemon does for its own ends, at the word
    /// of `by` where it knows who asked: what the person queued is not told
    /// to wait.
    pub fn interrupt_run(
        &self,
        run: crate::model::RunId,
        by: Option<crate::chat::StopCause>,
    ) -> Result<(), Rejection> {
        self.interrupt(Some(run), false, false, by)
    }
    /// Stops the turn for the daemon's own ends, such as an update: what the
    /// person queued is not told to wait for them.
    pub fn interrupt_for_daemon(&self, run: Option<crate::model::RunId>) -> Result<(), Rejection> {
        self.interrupt(run, false, false, Some(crate::chat::StopCause::Cagents))
    }
    /// Stops the turn as someone asked, from outside the conversation: `by`,
    /// where it is known who.
    pub fn interrupt_owned(
        &self,
        run: Option<crate::model::RunId>,
        including_subagents: bool,
        by: Option<crate::chat::StopCause>,
    ) -> Result<(), Rejection> {
        self.interrupt(run, including_subagents, true, by)
    }
    fn interrupt(
        &self,
        run: Option<crate::model::RunId>,
        including_subagents: bool,
        by_owner: bool,
        by: Option<crate::chat::StopCause>,
    ) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.interrupt_owned(run, including_subagents, by_owner, by),
            Owner::Remote(remote) => remote.interrupt(run, including_subagents, by_owner, by),
        }
    }
    /// The conversation's turn under way, for [`Self::interrupt_interactive_turn`].
    /// `None` also for a retained helper too old to stop only that turn: its
    /// stop reaches whatever runs when it is read, which after reconnecting
    /// can be a later turn.
    pub fn interactive_turn(&self) -> Option<InteractiveTurn> {
        let generation = match &self.0 {
            Owner::Local(local) => {
                super::active_parent_turn(&local.0.state.lock().unwrap_or_else(|p| p.into_inner()))?
            }
            Owner::Remote(remote) => {
                let state = remote.state();
                if !state.stops_one_turn || state.parent_turn != Some(true) {
                    return None;
                }
                state.close.turn_generation
            }
        };
        Some(InteractiveTurn {
            actor: self.clone(),
            generation,
        })
    }
    /// Stops `turn` if it is still under way. One that ended, or whose actor
    /// was replaced, needs no stop: the follow-up can go. A turn that began
    /// after it is left alone, and refused with [`super::ANOTHER_TURN`].
    pub fn interrupt_interactive_turn(
        &self,
        turn: &InteractiveTurn,
        by: Option<crate::chat::StopCause>,
    ) -> Result<(), Rejection> {
        if !self.same_actor(&turn.actor) {
            return Ok(());
        }
        match &self.0 {
            Owner::Local(local) => local.interrupt_turn(turn.generation, by),
            Owner::Remote(remote) => remote.interrupt_turn(turn.generation, by),
        }
    }
    /// Whether the conversation's owner knows [`Self::stop_task`].
    pub fn stops_tasks(&self) -> bool {
        match &self.0 {
            Owner::Local(_) => true,
            Owner::Remote(remote) => remote.state().stops_one_task,
        }
    }
    /// Stops the one task the snapshot's `left_running` lists as `item`, and
    /// waits up to 10 seconds to hear how that went.
    pub fn stop_task(&self, item: String) -> Result<(), Rejection> {
        if !self.stops_tasks() {
            return Err(Rejection::Refused(
                "This chat can't stop one command until its agent is restarted".into(),
            ));
        }
        match &self.0 {
            Owner::Local(local) => local.stop_task(item),
            Owner::Remote(remote) => remote.stop_task(item),
        }
    }
    /// Whether the conversation's owner knows [`Self::branch_before`].
    pub fn branches_before(&self) -> bool {
        match &self.0 {
            Owner::Local(_) => true,
            Owner::Remote(remote) => remote.state().branches_before,
        }
    }
    /// Starts a conversation called `name` that holds what came before the
    /// reader's message `item`, and waits for it: the snapshot's `forked`
    /// then names it. Making it can take a minute.
    pub fn branch_before(&self, item: String, name: String) -> Result<(), Rejection> {
        if !self.branches_before() {
            return Err(Rejection::Refused(crate::chat::BRANCHES_ELSEWHERE.into()));
        }
        match &self.0 {
            Owner::Local(local) => local.branch_before(item, name),
            Owner::Remote(remote) => remote.branch_before(item, name),
        }
    }
    pub fn update_native_source(
        &self,
        source: chat::Session,
        execution_console: Option<crate::model::LaunchRecipe>,
        paired_holder: Option<crate::terminal::holder::Record>,
    ) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => {
                local.update_native_source(source, execution_console, paired_holder)
            }
            Owner::Remote(remote) => remote.call(
                "update_source",
                serde_json::json!([source, execution_console, paired_holder]),
            ),
        }
    }
    pub fn set_visible(&self, visible: bool) {
        match &self.0 {
            Owner::Local(local) => local.set_visible(visible),
            Owner::Remote(remote) => remote.set_visible(visible),
        }
    }
    pub fn observe_next_update(&self) -> u64 {
        match &self.0 {
            Owner::Local(local) => local.observe_next_update(),
            Owner::Remote(remote) => remote.observe_next_update(),
        }
    }
    /// Counts generations on from `generation`, the last that the actor this
    /// one replaces reached, so a window that followed that one takes what
    /// this one says for newer. A helper counts its own.
    pub fn continue_from(&self, generation: u64) {
        if let Owner::Local(local) = &self.0 {
            local.continue_from(generation);
        }
    }
    /// Answer a changed files query from the cached edit metadata. Only
    /// [`Command::queries_file_changes`] commands are queries.
    pub fn file_query(&self, command: &Command) -> Result<chat::FileChangeReply, ReadFailure> {
        let reply = match &self.0 {
            Owner::Local(local) => local.file_query(command)?,
            Owner::Remote(remote) => remote.file_query(command)?,
        };
        reply.ok_or_else(|| ReadFailure::from("Expected a changed files query".to_string()))
    }
    /// Finds text in the cached conversation. `None` from a helper that
    /// predates the search.
    pub fn find(
        &self,
        request: &chat::find::Request,
    ) -> Result<Option<chat::find::Found>, ReadFailure> {
        match &self.0 {
            Owner::Local(local) => Ok(Some(local.find(request)?)),
            Owner::Remote(remote) => remote.find(request),
        }
    }
    /// What the person wrote in the conversation after `since`, in Unix
    /// milliseconds, or in all of it for 0. `None` from a helper that
    /// predates the question.
    pub fn asked(&self, since: u64) -> Result<Option<chat::asked::Asked>, ReadFailure> {
        match &self.0 {
            Owner::Local(local) => Ok(Some(local.asked(since)?)),
            Owner::Remote(remote) => remote.asked(since),
        }
    }
    /// Copy is served by the same Store which published the immutable source.
    pub fn text_copy(
        &self,
        source: &chat::TextCopySource,
        offset: u64,
    ) -> Result<chat::TextCopyPage, String> {
        match &self.0 {
            Owner::Local(local) => local.text_copy(source, offset),
            Owner::Remote(remote) => remote.text_copy(source, offset),
        }
    }
    pub fn history_is_covered_by(&self, reloaded: &Store) -> Result<bool, String> {
        match &self.0 {
            Owner::Local(local) => local.history_is_covered_by(reloaded),
            Owner::Remote(_) => Err(
                "Retained provider ownership requires authenticated close before release".into(),
            ),
        }
    }
    pub fn is_read_only_history(&self) -> bool {
        matches!(&self.0, Owner::Local(local) if local.is_read_only_history())
    }
    /// Whether this attachment runs a provider. Saved history readers stay
    /// resident, and completed providers can still own other work.
    pub fn provider_running(&self) -> bool {
        matches!(
            self.provider_state(),
            ProviderState::Running | ProviderState::Retiring
        )
    }

    /// Whether this attachment's provider process is confirmed to have exited
    /// or been parked (never true for preserved holders, shared servers,
    /// read-only history attachments, or a helper that may still own work).
    pub fn provider_confirmed_stopped(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.provider_confirmed_stopped(),
            Owner::Remote(remote) => {
                let state = remote.state();
                state.completed && !state.owns_work
            }
        }
    }

    pub fn provider_state(&self) -> ProviderState {
        match &self.0 {
            Owner::Remote(remote) => {
                let retirement_unconfirmed = remote.retirement_unconfirmed();
                let state = remote.state();
                if state.completed {
                    if state.provider_parked {
                        ProviderState::Parked
                    } else {
                        ProviderState::Exited
                    }
                } else if state.provider_parked
                    || (state.failure.is_none() && retirement_unconfirmed)
                {
                    ProviderState::Retiring
                } else {
                    ProviderState::Running
                }
            }
            Owner::Local(local)
                if local
                    .0
                    .provider_parked
                    .load(std::sync::atomic::Ordering::Acquire) =>
            {
                if local.is_completed() {
                    ProviderState::Parked
                } else {
                    ProviderState::Retiring
                }
            }
            Owner::Local(local) if !local.is_read_only_history() && !local.is_completed() => {
                ProviderState::Running
            }
            Owner::Local(_) => ProviderState::Exited,
        }
    }
    pub fn resident_generation(&self) -> u64 {
        match &self.0 {
            Owner::Local(local) => {
                local
                    .0
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .generation
            }
            Owner::Remote(remote) => remote.state().generation,
        }
    }
    /// [`Self::resident_generation`], or that of a newer snapshot already
    /// handed out. A window drops what is announced at an older generation
    /// than the snapshot it opened with.
    pub fn seen_generation(&self) -> u64 {
        match &self.0 {
            Owner::Local(_) => self.resident_generation(),
            Owner::Remote(remote) => remote.seen_generation(),
        }
    }
    pub fn try_close_if_idle(&self, generation: u64) -> Result<IdleCloseOutcome, String> {
        match &self.0 {
            Owner::Local(local) => local.try_close_if_idle(generation),
            Owner::Remote(remote) => remote.try_close_if_idle(generation),
        }
    }
    /// Ends an idle conversation's provider when `generation` is still
    /// current, with `detached` deciding what it leaves running, as a close
    /// does. False means the conversation changed and nothing stopped.
    pub fn try_stop_if_idle(
        &self,
        generation: u64,
        detached: crate::daemon::owned_children::DetachedWork,
    ) -> Result<bool, String> {
        match &self.0 {
            Owner::Local(local) => local.try_stop_if_idle(generation, detached),
            Owner::Remote(remote) => remote.try_stop_if_idle(generation, detached),
        }
    }
    pub fn supports_provider_retirement(&self) -> bool {
        match &self.0 {
            Owner::Remote(remote) => remote.supports_provider_retirement(),
            Owner::Local(local) => {
                let owned_codex = cfg!(target_os = "linux")
                    && matches!(
                        local
                            .0
                            .state
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .native_continuity,
                        crate::chat::NativeContinuity::Durable { .. }
                    );
                owned_codex || local.preserves_tool_rules()
            }
        }
    }

    /// A completed provider that its helper deliberately parked while idle.
    pub fn provider_parked(&self) -> bool {
        self.provider_state() == ProviderState::Parked
    }

    /// Whether the provider, if it is idle, was asked to end and leave its chat
    /// paused. Where its helper didn't answer, the caller decides who waits.
    pub fn try_retire_idle_provider(
        &self,
        generation: u64,
        detached: crate::daemon::owned_children::DetachedWork,
    ) -> Result<bool, RetirementUnconfirmed> {
        match &self.0 {
            Owner::Remote(remote) => remote.try_retire_idle_provider(generation, detached),
            Owner::Local(local) => Ok(local.try_retire_idle_provider(generation, detached)?),
        }
    }
    pub fn usage(&self) -> chat::Usage {
        match &self.0 {
            Owner::Local(local) => local.usage(),
            Owner::Remote(remote) => remote.state().usage.clone(),
        }
    }
    pub fn refresh_retained_state(&self) -> Result<(), String> {
        match &self.0 {
            Owner::Local(_) => Ok(()),
            Owner::Remote(remote) => remote.refresh_state(),
        }
    }
    /// [`Self::refresh_retained_state`], bounded by `deadline`.
    pub fn refresh_retained_state_until(&self, deadline: std::time::Instant) -> Result<(), String> {
        match &self.0 {
            Owner::Local(_) => Ok(()),
            Owner::Remote(remote) => remote.refresh_state_until(deadline),
        }
    }
    pub fn continuity_loss(&self) -> Option<super::retained_actor::journal::ContinuityLoss> {
        match &self.0 {
            Owner::Local(_) => None,
            Owner::Remote(remote) => remote.state().continuity_loss.clone(),
        }
    }
    pub fn ack_continuity_loss(&self, id: uuid::Uuid) -> Result<(), String> {
        match &self.0 {
            Owner::Local(_) => {
                Err("This local actor has no retained continuity loss receipt".into())
            }
            Owner::Remote(remote) => remote.call("ack_loss", serde_json::json!([id])),
        }
    }
    pub fn retained_runs(&self) -> Vec<crate::model::RunId> {
        match &self.0 {
            Owner::Local(_) => Vec::new(),
            Owner::Remote(remote) => remote.state().retained_runs.clone(),
        }
    }

    /// The latest genuine turn start and the outbox sequence preceding it.
    pub fn retained_attention_turn(
        &self,
        sequence: Option<u64>,
    ) -> Result<Option<(u64, u64)>, String> {
        match &self.0 {
            Owner::Remote(remote) => remote.attention_turn(sequence),
            Owner::Local(_) => Ok(None),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn attachment_snapshot(&self) -> Snapshot {
        match &self.0 {
            Owner::Local(local) => local.snapshot(None).expect("unconditional local snapshot"),
            Owner::Remote(remote) => remote.attachment_snapshot(),
        }
    }
    /// The items changed since the last call, whole, and whether the
    /// conversation is working; see [`super::Unread`].
    pub fn unread(&self, again: &[String]) -> Result<(super::Unread, bool), String> {
        match &self.0 {
            Owner::Local(local) => local.unread(again),
            Owner::Remote(remote) => remote.unread(again),
        }
    }
    pub fn snapshot(&self, after: Option<u64>) -> Option<Snapshot> {
        match &self.0 {
            Owner::Local(local) => local.snapshot(after),
            Owner::Remote(remote) => remote.snapshot(after),
        }
    }
    /// The conversation with its newest messages, wherever its readers have
    /// moved the window [`Self::snapshot`] gives. It fails rather than give
    /// older messages as the newest, as a helper that predates this read
    /// would while a reader is elsewhere in the conversation.
    pub fn newest(&self) -> Result<Snapshot, ReadFailure> {
        match &self.0 {
            Owner::Local(local) => Ok(local.newest()?),
            Owner::Remote(remote) => remote.newest(),
        }
    }
    /// Moves the window [`Self::snapshot`] gives to the newest messages of a
    /// closed retained conversation, for one who opens it. It stays the same
    /// publication, so a reader who has it keeps the page they are on. A
    /// conversation that is not closed is left as it is.
    pub fn show_end(&self) {
        if let Owner::Remote(remote) = &self.0 {
            remote.show_end();
        }
    }
    /// What one reader wants to be shown of the conversation, wherever the
    /// window [`Self::presentation_wire`] gives was moved to.
    pub fn own_window(
        &self,
        ask: &chat::own_window::Ask,
    ) -> Result<
        (
            chat::own_window::Scope,
            crate::terminal_ipc::PreparedResponse,
        ),
        ReadFailure,
    > {
        match &self.0 {
            Owner::Local(local) => {
                let (scope, response) = local.own_window(ask)?;
                Ok((scope, response.into()))
            }
            Owner::Remote(remote) => remote.own_window(ask),
        }
    }
    pub fn presentation_wire(
        &self,
        chat_id: crate::model::TerminalId,
        after: Option<u64>,
    ) -> Result<crate::terminal_ipc::PreparedResponse, ReadFailure> {
        match &self.0 {
            Owner::Local(local) => Ok(local
                .presentation(chat_id, after)
                .unwrap_or(crate::terminal_ipc::ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: None,
                })
                .into()),
            Owner::Remote(remote) => remote.presentation_wire(chat_id, after),
        }
    }

    pub fn read_lean_local(
        &self,
        provider: crate::agent::Provider,
        ask: &crate::chat::lean::ReadAsk,
    ) -> Option<crate::chat::lean::ReadReply> {
        match &self.0 {
            Owner::Local(local) => Some(local.read_lean(provider, ask)),
            Owner::Remote(_) => None,
        }
    }

    pub fn seed_lean_cache(
        &self,
        generation: u64,
        order: Vec<String>,
        summaries: Vec<(
            crate::chat::lean::SubagentSummary,
            Option<String>,
            Option<String>,
        )>,
    ) {
        if let Owner::Remote(remote) = &self.0 {
            remote.seed_lean_cache(generation, order, summaries);
        }
    }

    pub fn convert_lean_response(
        &self,
        provider: crate::agent::Provider,
        response: crate::terminal_ipc::PreparedResponse,
        ask: &crate::chat::lean::ReadAsk,
    ) -> Result<crate::chat::lean::ReadReply, ReadFailure> {
        match &self.0 {
            Owner::Remote(remote) => remote.convert_lean_response(provider, response, ask),
            Owner::Local(local) => {
                use crate::chat::lean::{self, LeanDelta, ReadReply};
                let decoded = match response {
                    crate::terminal_ipc::PreparedResponse::Decoded(response) => response,
                    crate::terminal_ipc::PreparedResponse::EncodedChat { bytes, .. } => {
                        postcard::from_bytes(&bytes).map_err(|error| {
                            ReadFailure::from(format!("Cannot decode chat reply: {error}"))
                        })?
                    }
                };
                match decoded {
                    crate::terminal_ipc::ServerResponse::ChatSnapshot {
                        snapshot: None, ..
                    } => {
                        if let Some(focused) = &ask.focused_subagent
                            && !ask.has_focused_items
                            && let Some((generation, items)) = local.focused_subagent_items(focused)
                        {
                            return Ok(ReadReply::Subagent {
                                generation,
                                id: focused.clone(),
                                items,
                            });
                        }
                        Ok(ReadReply::Unchanged)
                    }
                    crate::terminal_ipc::ServerResponse::ChatSnapshot {
                        snapshot: Some(mut snapshot),
                        ..
                    } => {
                        let (summaries, sections, focused_child) = lean::strip_snapshot(
                            provider,
                            &mut snapshot,
                            ask.focused_subagent.as_deref(),
                        );
                        Ok(ReadReply::Snapshot {
                            snapshot: Box::new(snapshot),
                            subagents: summaries,
                            sections,
                            focused_child,
                        })
                    }
                    crate::terminal_ipc::ServerResponse::ChatUpdate { update, .. } => {
                        let mut summaries = local.subagent_summaries(provider);
                        let fresh = summaries.clone();
                        let focused_full_items =
                            ask.focused_subagent.as_deref().and_then(|focused| {
                                (!ask.has_focused_items)
                                    .then(|| local.focused_subagent_items(focused).map(|(_, i)| i))
                                    .flatten()
                            });
                        let delta = LeanDelta::from_presentation(
                            provider,
                            update,
                            ask,
                            &mut summaries,
                            None,
                            focused_full_items,
                            Some(&fresh),
                        );
                        Ok(ReadReply::Delta(Box::new(delta)))
                    }
                    _ => Err(ReadFailure::from(
                        "Unexpected chat presentation reply".to_owned(),
                    )),
                }
            }
        }
    }
    pub fn session_id(&self) -> Option<String> {
        match &self.0 {
            Owner::Local(local) => local.session_id(),
            Owner::Remote(remote) => remote.state().session_id.clone(),
        }
    }
    /// Read the published identity without waiting behind actor state work.
    /// An outer `None` means the snapshot is busy.
    pub fn try_session_id(&self) -> Option<Option<String>> {
        match &self.0 {
            Owner::Local(local) => {
                super::session_id_if_available(&local.0.state, |state| &state.session_id)
            }
            Owner::Remote(remote) => remote.try_session_id(),
        }
    }
    pub fn antigravity_transcript_home(
        &self,
    ) -> Option<&chat::protocol::AntigravityTranscriptHome> {
        match &self.0 {
            Owner::Local(local) => local.0.antigravity_transcript_home.as_ref(),
            Owner::Remote(_) => None,
        }
    }
    pub fn is_ready(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.is_ready(),
            Owner::Remote(remote) => remote.state().ready,
        }
    }
    /// How long a server this conversation launched has waited behind another
    /// process's file lock. A retained remote actor launches none here.
    pub fn startup_lock_wait(&self) -> std::time::Duration {
        match &self.0 {
            Owner::Local(local) => local.startup_lock_wait(),
            Owner::Remote(_) => std::time::Duration::ZERO,
        }
    }
    pub fn confirmed_session_id(&self) -> Option<String> {
        match &self.0 {
            Owner::Local(local) => local.confirmed_session_id(),
            Owner::Remote(remote) => remote.state().confirmed_session.clone(),
        }
    }
    /// `source` under the conversation its provider confirmed, as whoever
    /// holds the provider knows it. A helper recognizes only the recipe it was
    /// started with, so just a provider held here has its conversation named
    /// in its recipe too.
    pub fn confirmed_source(&self, source: &chat::Session) -> Result<chat::Session, String> {
        let mut confirmed = source.clone();
        if let Some(session) = self.confirmed_session_id() {
            confirmed.launch.session_id = Some(session);
        }
        confirmed.native_continuity = self.native_continuity();
        if !self.is_remote() {
            crate::chat::protocol::align_resume_identity(&mut confirmed.launch)?;
        }
        Ok(confirmed)
    }
    pub fn launch_account_scope(&self) -> Result<&crate::account::scope::LaunchAccountScope, &str> {
        match &self.0 {
            Owner::Local(local) => local.launch_account_scope(),
            Owner::Remote(remote) => remote.launch_account_scope(),
        }
    }
    pub fn execution_environment(&self) -> crate::terminal_ipc::ChatExecutionEnvironment {
        match &self.0 {
            Owner::Local(local) => local.execution_environment(),
            Owner::Remote(remote) => remote.execution_environment(),
        }
    }
    /// The environment the provider was started with, before the daemon's
    /// transient additions: what a successor would have to recreate.
    pub fn recovery_environment(&self) -> BTreeMap<String, String> {
        match &self.0 {
            Owner::Local(local) => local.recovery_environment(),
            Owner::Remote(remote) => remote.recovery_environment(),
        }
    }
    pub fn is_completed(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.is_completed(),
            Owner::Remote(remote) => remote.state().completed,
        }
    }
    /// Whether this worker stopped acknowledging commands. Cleanup can still
    /// be outstanding after the local worker has stopped consuming them.
    pub fn worker_stopped(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => {
                local.is_completed() || local.0.draining.load(std::sync::atomic::Ordering::Acquire)
            }
            Owner::Remote(remote) => remote.state().completed,
        }
    }
    #[cfg(target_os = "linux")]
    pub fn native_exit_pending(&self) -> bool {
        matches!(&self.0, Owner::Local(local) if local.native_exit_pending())
    }
    #[cfg(target_os = "linux")]
    pub fn settle_lost_native_owner(&self) -> super::NativeExit {
        match &self.0 {
            Owner::Local(local) => local.settle_lost_native_owner(),
            Owner::Remote(_) => super::NativeExit::Unobservable,
        }
    }
    /// Provider-owned input observed at verified exit. The live snapshot
    /// remains a bounded presentation and may only show previews.
    pub fn exited_recovery_queue(&self) -> Option<Vec<chat::QueuedMessage>> {
        match &self.0 {
            Owner::Local(local) => local.exited_recovery_queue().map(|queue| queue.to_vec()),
            Owner::Remote(remote) => remote.exited_recovery_queue(),
        }
    }
    /// Strictly reads the recovery queue observed at verified exit without
    /// deleting or mutating any files or in-memory state.
    pub fn read_carried_limit_queue(&self) -> Result<Vec<chat::QueuedMessage>, String> {
        match &self.0 {
            Owner::Local(local) => local.read_carried_limit_queue(),
            Owner::Remote(remote) => remote.read_exited_recovery_queue_strict(),
        }
    }
    /// Clears the retired actor's recovery queue copy once custody has durably
    /// moved into `exited_queue_archive`: clears the in-memory copy for local
    /// actors and clears `.final-queue` / receipt metadata for retained actors.
    pub fn clear_retired_recovery_queue(&self) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => {
                local.clear_exited_recovery_queue();
                Ok(())
            }
            Owner::Remote(remote) => remote.clear_retired_recovery_queue(),
        }
    }
    pub fn failure(&self) -> Option<String> {
        match &self.0 {
            Owner::Local(local) => local.failure(),
            Owner::Remote(remote) => remote.state().failure.clone(),
        }
    }
    /// When the latest turn finished, in daemon Unix milliseconds, which
    /// dates the failure it may have ended with.
    pub fn finished_at(&self) -> Option<u64> {
        match &self.0 {
            Owner::Local(local) => local.finished_at(),
            Owner::Remote(remote) => remote.state().finished_at,
        }
    }
    /// Whether a local provider has ended a turn it started since it opened.
    /// Unlike [`Self::finished_at`], a later turn doesn't take that back.
    pub fn ended_a_turn(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => {
                let state = local.0.state.lock().unwrap_or_else(|p| p.into_inner());
                state.ended_turn.is_some() || state.finished_at.is_some()
            }
            Owner::Remote(_) => false,
        }
    }
    /// The conversation's prompt cache activity, and the context its next
    /// request reads, as of the latest observation.
    pub fn prompt_cache(&self) -> (chat::prompt_cache::Activity, u64) {
        match &self.0 {
            Owner::Local(local) => (local.prompt_cache(), local.context_tokens()),
            Owner::Remote(remote) => {
                let state = remote.state();
                (state.prompt_cache.clone(), state.usage.context_tokens)
            }
        }
    }
    pub fn owns_work(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.owns_work(),
            Owner::Remote(remote) => remote.owns_work(),
        }
    }
    /// The parent turn's activity, sampled without hydrating a transcript.
    /// A background child can keep working while the parent takes a prompt.
    pub fn parent_activity(&self) -> Option<crate::agent_execution::State> {
        use crate::agent_execution::State;
        let (busy, waiting, exited) = match &self.0 {
            Owner::Local(local) => {
                let state = local.0.state.lock().unwrap_or_else(|p| p.into_inner());
                (
                    state.busy,
                    state.waiting || !state.requests.is_empty(),
                    state.exited,
                )
            }
            Owner::Remote(remote) => {
                let state = remote.state();
                (
                    state.busy,
                    state.waiting || !state.requests.is_empty(),
                    state.close.exited,
                )
            }
        };
        if exited {
            None
        } else if waiting {
            Some(State::Waiting)
        } else {
            busy.then_some(State::Running)
        }
    }

    pub fn activity(&self) -> crate::agent::ActivityState {
        match &self.0 {
            Owner::Local(local) => local.activity(),
            Owner::Remote(remote) => remote.state().status().0,
        }
    }

    /// [`Self::activity`], with what goes on for an agent that does nothing
    /// itself, sampled together.
    pub fn status(
        &self,
    ) -> (
        crate::agent::ActivityState,
        Option<crate::agent::background::Background>,
    ) {
        match &self.0 {
            Owner::Local(local) => local.status(),
            Owner::Remote(remote) => remote.state().status(),
        }
    }

    /// The authenticated retained publication covering this outcome. A
    /// journal sequence can become readable before that publication.
    pub fn retained_waiting_resolution(
        &self,
        through: Option<u64>,
    ) -> Option<super::RetainedWaiting> {
        match &self.0 {
            Owner::Remote(remote) => remote.waiting_resolution(through),
            Owner::Local(_) => None,
        }
    }
    /// Whether the conversation's own turn is under way or awaiting the user,
    /// apart from its background children.
    pub fn turn_accepted(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.turn_accepted(),
            Owner::Remote(remote) => {
                let state = remote.state();
                state.busy || state.waiting || !state.requests.is_empty()
            }
        }
    }
    pub fn update_activity(&self) -> (bool, bool) {
        match &self.0 {
            Owner::Local(local) => local.update_activity(),
            Owner::Remote(remote) => {
                let state = remote.state();
                (
                    state.working
                        || state.waiting
                        || !state.requests.is_empty()
                        || !state.work_hold().subagents.is_empty(),
                    state.ready,
                )
            }
        }
    }
    /// What holds the conversation, in the terms its reader knows it by.
    pub fn work_hold(&self) -> chat::WorkHold {
        match &self.0 {
            Owner::Local(local) => local.work_hold(),
            Owner::Remote(remote) => remote.state().work_hold(),
        }
    }
    /// How many turns the provider has started; see
    /// [`chat::Snapshot::turn_generation`].
    pub fn turn_generation(&self) -> u64 {
        match &self.0 {
            Owner::Local(local) => local.turn_generation(),
            Owner::Remote(remote) => remote.state().close.turn_generation,
        }
    }
    /// The conversation's current turn generation, whether cagents started it
    /// on schedule, and whether it is still running, sampled atomically.
    pub fn turn_state(&self) -> TurnState {
        match &self.0 {
            Owner::Local(local) => local.turn_state(),
            Owner::Remote(remote) => {
                let state = remote.state();
                TurnState {
                    generation: state.close.turn_generation,
                    scheduled: state.scheduled_turn,
                    running: !state.completed && !state.idle,
                    outcome: state.turn_outcome,
                }
            }
        }
    }
    pub fn is_idle(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.is_idle(),
            Owner::Remote(remote) => remote.state().idle,
        }
    }
    /// Whether the courier may start a turn now: the conversation is idle
    /// and its provider holds nothing the person queued.
    pub fn takes_courier(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.takes_courier(),
            Owner::Remote(remote) => {
                let state = remote.state();
                state.idle && !state.queued_input
            }
        }
    }
    /// Whether the provider currently holds locally buffered user messages
    /// solely because of a usage limit.
    pub fn limit_held_queue(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.limit_held_queue(),
            Owner::Remote(remote) => remote.state().limit_held_queue,
        }
    }
    /// Whether an account-limit move may proceed: either [`Self::takes_courier`]
    /// holds, or the conversation is idle and ready with a queue held solely
    /// for a usage limit.
    pub fn takes_courier_for_limit_move(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.takes_courier_for_limit_move(),
            Owner::Remote(remote) => {
                let state = remote.state();
                state.idle && (!state.queued_input || state.limit_held_queue)
            }
        }
    }
    /// How the courier may give the conversation messages now: to start a
    /// turn while it [takes the courier](Self::takes_courier), or steered
    /// into a running turn its agent takes messages into, with nothing the
    /// person queued or must answer first. `None` while it takes neither. A
    /// helper that predates steering offers only the first.
    pub fn courier_entry(&self) -> Option<CourierEntry> {
        match &self.0 {
            Owner::Local(local) => local.courier_entry(),
            Owner::Remote(remote) => {
                let state = remote.state();
                if state.idle && !state.queued_input {
                    Some(CourierEntry::Prompt)
                } else {
                    state.steers_courier.then_some(CourierEntry::Steer)
                }
            }
        }
    }
    /// Whether the conversation's agent takes the courier's messages into its
    /// running turns at all, even if this one takes none at the moment: its
    /// provider may still hold an earlier message, or the turn may wait on a
    /// question. A helper that predates it reports no.
    pub fn takes_courier_steers(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.takes_courier_steers(),
            Owner::Remote(remote) => remote.state().takes_courier_steers,
        }
    }
    /// The provider-confirmed permission mode. A local actor reads it
    /// without publishing a snapshot.
    pub fn permission_mode(&self) -> Option<String> {
        match &self.0 {
            Owner::Local(local) => local.permission_mode(),
            Owner::Remote(remote) => remote
                .snapshot(None)
                .and_then(|snapshot| snapshot.permission_mode),
        }
    }

    /// The permission mode in force, and the one that counts from the next
    /// turn where that is another, as they were at one moment.
    pub fn permission_modes(&self) -> (Option<String>, Option<String>) {
        match &self.0 {
            Owner::Local(local) => local.permission_modes(),
            Owner::Remote(remote) => remote.snapshot(None).map_or((None, None), |snapshot| {
                (snapshot.permission_mode, snapshot.next_permission_mode)
            }),
        }
    }

    /// The permission mode asked for last, where the provider answered that it
    /// doesn't take it. A helper from an earlier version never says so.
    pub fn refused_permission_mode(&self) -> Option<String> {
        match &self.0 {
            Owner::Local(local) => local.refused_permission_mode(),
            Owner::Remote(remote) => remote
                .snapshot(None)
                .and_then(|snapshot| snapshot.refused_permission_mode),
        }
    }

    /// What this process left for the conversation's next one to finish; see
    /// [`Snapshot::left_to_do`](crate::chat::Snapshot::left_to_do). It follows
    /// the ID of the conversation it is for.
    pub fn left_to_do(&self) -> Option<(String, String)> {
        match &self.0 {
            Owner::Local(local) => local.left_to_do(),
            // Only Codex says any, which never runs in a helper. This is asked
            // of every open chat again and again, and a helper would answer
            // with its whole snapshot.
            Owner::Remote(_) => None,
        }
    }

    /// The fork made last of this chat, with what it lacks; see
    /// [`Snapshot::fork_made`](crate::chat::Snapshot::fork_made).
    pub fn fork_made(&self) -> Option<crate::chat::ForkMade> {
        match &self.0 {
            Owner::Local(local) => local.fork_made(),
            Owner::Remote(remote) => remote
                .snapshot(None)
                .and_then(|snapshot| snapshot.fork_made),
        }
    }

    /// The permission mode of the next turn, which is what was chosen last as
    /// far as the provider has said.
    pub fn permission_mode_ahead(&self) -> Option<String> {
        let (now, next) = self.permission_modes();
        next.or(now)
    }

    /// As [`Self::permission_mode_ahead`], for one looked at again and again: a
    /// helper is asked for its snapshot only where that changed since `seen`,
    /// the generation the mode was read at last. Where it doesn't answer, the
    /// mode is the one seen.
    pub fn permission_mode_ahead_since(
        &self,
        seen: &mut Option<(u64, Option<String>)>,
    ) -> Option<String> {
        match &self.0 {
            Owner::Local(_) => self.permission_mode_ahead(),
            Owner::Remote(remote) => {
                let after = seen.as_ref().map(|(generation, _)| *generation);
                if let Some(snapshot) = remote.snapshot(after) {
                    let ahead = snapshot.next_permission_mode.or(snapshot.permission_mode);
                    *seen = Some((snapshot.generation, ahead));
                }
                seen.as_ref().and_then(|(_, mode)| mode.clone())
            }
        }
    }

    /// Whether the permission mode is known to say all that the conversation may
    /// not do; see [`Adapter::mode_tells_all`](crate::chat::protocol::Adapter::mode_tells_all).
    /// Only Codex can have more to it, which never runs in a helper.
    pub fn mode_tells_all(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.mode_tells_all(),
            Owner::Remote(_) => false,
        }
    }

    /// The permission mode the person chose last, where the provider stopped
    /// without having shown it.
    pub fn unanswered_permission_mode(&self) -> Option<String> {
        match &self.0 {
            Owner::Local(local) => local.unanswered_permission_mode(),
            Owner::Remote(_) => None,
        }
    }

    /// Whether the chat ended without cagents asking it to. Also true where it
    /// only lost its connection, and the server still runs.
    pub fn ended_by_itself(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.ended_by_itself(),
            Owner::Remote(_) => false,
        }
    }

    /// Whether a server that ended by itself may have left work that starts as
    /// soon as the conversation is open again.
    pub fn may_begin_when_reopened(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.may_begin_when_reopened(),
            Owner::Remote(_) => false,
        }
    }

    pub fn local_model_settings(&self) -> Option<(Option<String>, Option<String>)> {
        let Owner::Local(local) = &self.0 else {
            return None;
        };
        let state = local.0.state.lock().unwrap_or_else(|p| p.into_inner());
        Some((state.selected_model.clone(), state.reasoning.clone()))
    }

    pub fn codex_idle_policy(&self) -> Option<super::super::protocol::codex::IdleResumePolicy> {
        let Owner::Local(local) = &self.0 else {
            return None;
        };
        local
            .0
            .provider_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .codex_idle
            .clone()
    }

    pub fn antigravity_startup_policy(
        &self,
    ) -> Option<super::super::protocol::acp::antigravity::StartupPermissionPolicy> {
        match &self.0 {
            Owner::Local(local) => local
                .0
                .provider_policy
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .antigravity_startup
                .clone(),
            Owner::Remote(_) => None,
        }
    }

    pub fn stopped_antigravity_policy(
        &self,
    ) -> Option<super::super::protocol::acp::antigravity::StartupPermissionPolicy> {
        match &self.0 {
            Owner::Local(local) if local.is_completed() => local
                .0
                .stopped_continuity
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .antigravity_policy(),
            _ => None,
        }
    }
    /// The goal a stopped conversation was still to finish.
    pub fn unfinished_goal(&self) -> Option<String> {
        match &self.0 {
            Owner::Local(local) if local.is_completed() => local
                .0
                .stopped_continuity
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .unfinished_goal(),
            _ => None,
        }
    }

    /// Has the conversation say that `goal` stayed with the account it moved
    /// from, unless it has one here.
    pub fn goal_stayed_behind(&self, goal: String) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => local
                .enqueue_actor_command(super::ActorCommand::GoalStayedBehind(goal))
                .map(drop)
                .map_err(String::from),
            // Only Claude runs in one, whose goals move with its history.
            Owner::Remote(_) => Ok(()),
        }
    }

    /// Whether a stopped provider had answered every permission mode the
    /// person chose, so the mode it last reported is the one to go on in.
    pub fn stopped_mode_settled(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.stopped_mode_settled(),
            Owner::Remote(_) => false,
        }
    }

    /// What a stopped provider had queued, as it last said.
    pub fn stopped_queue(&self) -> Vec<super::super::QueuedMessage> {
        match &self.0 {
            Owner::Local(local) if local.is_completed() => local
                .0
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .queued_messages
                .clone(),
            _ => Vec::new(),
        }
    }

    /// What a stopped Codex thread last confirmed it may do. `None` when a
    /// change was still unanswered, or can't be asked for again.
    pub fn stopped_codex_policy(&self) -> Option<super::super::protocol::codex::ThreadPolicy> {
        match &self.0 {
            Owner::Local(local) if local.is_completed() => local
                .0
                .stopped_continuity
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .codex_policy(),
            _ => None,
        }
    }

    /// Launch-time restrictions on a conversation's delegation, which do not
    /// change with later account settings edits or provider mode events, only
    /// when the provider restarts in a new permission mode.
    pub fn delegation_restrictions(&self) -> Vec<crate::agent_execution::permission::Restriction> {
        match &self.0 {
            Owner::Local(local) => local.delegation_restrictions(),
            Owner::Remote(remote) => remote.delegation_restrictions(),
        }
    }
    /// What the leading pending request asks, in a line, read in place rather
    /// than copying the requests: a directory listing asks this of every
    /// session whenever one changes.
    pub fn request_summary(
        &self,
        directory: Option<&std::path::Path>,
    ) -> Option<chat::RequestSummary> {
        match &self.0 {
            Owner::Local(local) => local.request_summary(directory),
            // The actor elsewhere reads its requests as a local one does; a
            // helper that predates sending its readings offers nothing in
            // one tap.
            Owner::Remote(remote) => {
                let state = remote.state();
                let request = chat::leading_request(&state.requests)?;
                let mut summary =
                    request.summary(directory, state.request_readings.get(&request.id))?;
                summary.asked_at_ms = state.request_asked_at.get(&request.id).copied();
                Some(summary)
            }
        }
    }
    /// Unix milliseconds when the pending request `request_id` was first
    /// observed, when known.
    pub fn request_asked_at(&self, request_id: &str) -> Option<u64> {
        match &self.0 {
            Owner::Local(local) => local.request_asked_at(request_id),
            Owner::Remote(remote) => {
                let state = remote.state();
                (!state.completed
                    && state
                        .requests
                        .iter()
                        .any(|request| request.id == request_id))
                .then(|| state.request_asked_at.get(request_id).copied())
                .flatten()
            }
        }
    }
    /// Unix milliseconds when each currently open request was first observed.
    pub fn request_asked_at_map(&self) -> BTreeMap<String, u64> {
        match &self.0 {
            Owner::Local(local) => local.request_asked_at_map(),
            Owner::Remote(remote) => {
                let state = remote.state();
                if state.completed {
                    return BTreeMap::new();
                }
                state
                    .requests
                    .iter()
                    .filter_map(|request| {
                        state
                            .request_asked_at
                            .get(&request.id)
                            .copied()
                            .map(|at| (request.id.clone(), at))
                    })
                    .collect()
            }
        }
    }
    /// What a notice says of the leading pending request, without anything
    /// secret it asks for; `None` once none is pending.
    pub fn waiting_content(&self) -> Option<crate::notifications::Content> {
        match &self.0 {
            Owner::Local(local) => local.waiting_content(),
            Owner::Remote(remote) => {
                let state = remote.state();
                super::super::notification::waiting_content(state.title.as_deref(), &state.requests)
            }
        }
    }
    /// Current activity, leading pending request ID, waiting notification
    /// content, and resident generation sampled atomically under one
    /// resident-state lock.
    pub fn attention_state(
        &self,
    ) -> (
        crate::agent::ActivityState,
        Option<String>,
        Option<crate::notifications::Content>,
        u64,
    ) {
        match &self.0 {
            Owner::Local(local) => local.attention_state(),
            Owner::Remote(remote) => {
                let state = remote.state();
                let activity = state.status().0;
                let leading_request_id =
                    chat::leading_request(&state.requests).map(|request| request.id.clone());
                let content = if activity.waits_on_user() {
                    super::super::notification::waiting_content(
                        state.title.as_deref(),
                        &state.requests,
                    )
                } else {
                    None
                };
                (activity, leading_request_id, content, state.generation)
            }
        }
    }
    /// How the provider read `action` of the pending request `request_id`
    /// when it asked it: `None` for an action it reads neither way, and for
    /// any action of a retained helper that predates sending its readings.
    pub fn plain_answer(&self, request_id: &str, action: &str) -> Option<chat::PlainAnswer> {
        match &self.0 {
            Owner::Local(local) => local.plain_answer(request_id, action),
            Owner::Remote(remote) => remote
                .state()
                .request_readings
                .get(request_id)?
                .answers
                .get(action)
                .copied(),
        }
    }
    pub fn requests(&self) -> Vec<chat::Request> {
        match &self.0 {
            Owner::Local(local) => local.requests(),
            Owner::Remote(remote) => remote.state().requests.clone(),
        }
    }
    pub fn background_subagents(&self) -> Vec<String> {
        match &self.0 {
            Owner::Local(local) => local.background_subagents(),
            Owner::Remote(remote) => remote.state().background_subagents.clone(),
        }
    }
    /// How many background tasks the provider reports live, or `None` from
    /// a helper that predates reporting them.
    pub fn background_tasks(&self) -> Option<usize> {
        match &self.0 {
            Owner::Local(local) => Some(local.background_tasks()),
            Owner::Remote(remote) => remote.state().background_tasks,
        }
    }
    /// See [`chat::Snapshot::background_commands`]. A helper that predates
    /// reporting them reports none.
    pub fn background_commands(&self) -> Vec<String> {
        match &self.0 {
            Owner::Local(local) => local.background_commands(),
            Owner::Remote(remote) => remote.state().background_commands.clone(),
        }
    }
    /// See [`chat::Snapshot::worked_at_exit`]. A helper that predates
    /// reporting it reports `None` of an ended provider too.
    pub fn worked_at_exit(&self) -> Option<bool> {
        match &self.0 {
            Owner::Local(local) => local.worked_at_exit(),
            Owner::Remote(remote) => remote.state().worked_at_exit,
        }
    }
    /// Whether the provider has ended or is being taken down, so that its
    /// activity no longer says what it was doing.
    pub fn is_ending(&self) -> bool {
        self.worked_at_exit().is_some() || self.is_completed()
    }
    /// Whether the helper process that ran the provider is gone without
    /// saying how the provider ended.
    pub fn lost_helper(&self) -> bool {
        matches!(&self.0, Owner::Remote(remote) if remote.state().helper_lost)
    }
    /// Whether the daemon lost touch with the provider, which may work on.
    pub fn is_out_of_reach(&self) -> bool {
        matches!(&self.0, Owner::Remote(remote) if remote.state().attachment_lost)
    }
    /// The scripted helper can be told what cagents itself sends. Only before
    /// this handle is cloned.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_opens_frames(&mut self) {
        match &mut self.0 {
            Owner::Remote(remote) => remote.fixture_opens_frames(),
            Owner::Local(_) => panic!("only a retained actor has a helper"),
        }
    }
    /// Model the death of the helper process, which a fixture shares with
    /// the test.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_lose_helper(&self) {
        match &self.0 {
            Owner::Remote(remote) => remote.publish_lost("fixture", true),
            Owner::Local(_) => panic!("only a retained actor has a helper"),
        }
    }
    /// Forget what the closed conversation left here, as if its helper had
    /// retired without publishing it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_forget_end(&self) {
        match &self.0 {
            Owner::Remote(remote) => remote.forget_end_fixture(),
            Owner::Local(_) => panic!("only a retained actor has a helper"),
        }
    }
    /// See [`chat::Snapshot::latest`]. A helper that predates it knows none.
    pub fn latest(&self) -> Arc<chat::latest::Latest> {
        match &self.0 {
            Owner::Local(local) => local.latest(),
            Owner::Remote(remote) => remote.state().latest.clone(),
        }
    }
    /// Until when what the provider scheduled may still start a turn, if it
    /// scheduled anything; see [`chat::Schedule::pending_until`].
    pub fn schedule_pending_until(&self) -> Option<u64> {
        match &self.0 {
            Owner::Local(local) => local.schedule_pending_until(),
            Owner::Remote(remote) => remote.state().schedule_pending_until,
        }
    }
    /// Whether cagents keeps the conversation's schedule, which the daemon
    /// shows it with [`Command::ShowSchedule`] and runs with
    /// [`Command::RunScheduled`]; see [`chat::Capabilities::stops_schedule`].
    pub fn stops_schedule(&self) -> bool {
        match &self.0 {
            Owner::Local(local) => local.stops_schedule(),
            Owner::Remote(remote) => remote.state().stops_schedule,
        }
    }
    /// Shows `schedule` in a conversation whose provider has exited and
    /// whose schedule cagents keeps: it takes no commands, yet what is
    /// stopped there must leave its Scheduled section. False while it runs,
    /// when [`chat::Command::ShowSchedule`] shows it.
    pub fn show_settled_schedule(&self, schedule: chat::Schedule) -> bool {
        match &self.0 {
            Owner::Local(local) => local.show_settled_schedule(schedule),
            Owner::Remote(remote) => remote.show_settled_schedule(schedule),
        }
    }
    /// The schedule the conversation shows, as its outline; see
    /// [`chat::Schedule::outline`].
    pub fn schedule_outline(&self) -> chat::Schedule {
        match &self.0 {
            Owner::Local(local) => local.schedule_outline(),
            Owner::Remote(remote) => remote.state().schedule.clone(),
        }
    }
    /// See [`chat::BackgroundStops`].
    pub fn background_stops(&self) -> chat::BackgroundStops {
        match &self.0 {
            Owner::Local(local) => local.background_stops(),
            Owner::Remote(remote) => {
                let state = remote.state();
                chat::BackgroundStops {
                    subagents: state.background_subagents.clone(),
                    separately: state.stop_subagent,
                    with_turn: state.interrupt_stops_background,
                    turn: state.busy,
                }
            }
        }
    }
    /// Whether the conversation's own turn is under way, as opposed to a
    /// subagent of it waiting for a decision. `None` from a helper that
    /// predates reporting it.
    pub fn parent_turn_active(&self) -> Option<bool> {
        match &self.0 {
            Owner::Local(local) => {
                let state = local.0.state.lock().unwrap_or_else(|p| p.into_inner());
                Some(super::active_parent_turn(&state).is_some())
            }
            Owner::Remote(remote) => remote.state().parent_turn,
        }
    }
    /// Whether a Stop given at the publication `seen` came late: the turn it
    /// was for has ended, and a later one has started or, as `next_waiting`
    /// says, waits to be given its prompt. False wherever that isn't certain,
    /// such as from a helper that predates reporting it.
    pub fn stop_came_late(&self, seen: u64, next_waiting: bool) -> bool {
        let (ended, current) = match &self.0 {
            Owner::Local(local) => {
                let state = local.0.state.lock().unwrap_or_else(|p| p.into_inner());
                (
                    state.ended_turn.filter(|_| !state.exited),
                    state.turn_generation,
                )
            }
            Owner::Remote(remote) => {
                let state = remote.state();
                (
                    state.ended_turn.filter(|_| !state.completed),
                    state.close.turn_generation,
                )
            }
        };
        ended.is_some_and(|ended| ended.stop_came_late(seen, current, next_waiting))
    }
    pub fn interrupt_subagents(&self) -> Vec<String> {
        match &self.0 {
            Owner::Local(local) => local.interrupt_subagents(),
            Owner::Remote(remote) => remote.state().interrupt_subagents.clone(),
        }
    }
    /// Provider-confirmed model status from the local or retained owner.
    pub fn active_model(&self) -> (u64, Option<chat::ActiveModel>) {
        match &self.0 {
            Owner::Local(local) => local.active_model(),
            Owner::Remote(remote) => {
                let state = remote.state();
                (state.active_model_revision, state.active_model.clone())
            }
        }
    }
    /// How the provider addresses the conversation's subagents, where that
    /// is not by the IDs its snapshot lists them under.
    pub fn agent_addresses(&self) -> Vec<chat::AgentAddress> {
        match &self.0 {
            Owner::Local(local) => local.agent_addresses(),
            Owner::Remote(remote) => remote.state().agent_addresses.clone(),
        }
    }
    /// Latest account usage reports published by a retained helper.
    pub fn retained_account_reports(&self) -> Vec<Update> {
        match &self.0 {
            Owner::Local(_) => Vec::new(),
            Owner::Remote(remote) => remote.account_reports(),
        }
    }
    /// Pending side answers published by a retained helper.
    pub fn retained_side_answers(&self) -> Vec<chat::SideAnswer> {
        match &self.0 {
            Owner::Local(_) => Vec::new(),
            Owner::Remote(remote) => remote.side_answers(),
        }
    }
    /// What the conversation is called: the title its provider wrote, else
    /// one from what it opened with ([`super::ConversationNaming::title`]).
    pub fn title(&self) -> Option<String> {
        match &self.0 {
            Owner::Local(local) => local.title(),
            Owner::Remote(remote) => remote.title(),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn resource_lifetime(&self) -> Box<dyn Fn() -> bool> {
        match &self.0 {
            Owner::Local(local) => Box::new(local.resource_lifetime()),
            Owner::Remote(remote) => remote.resource_lifetime(),
        }
    }
    pub fn finish_retained_close(&self) -> Result<(), String> {
        match &self.0 {
            Owner::Local(_) => Ok(()),
            Owner::Remote(remote) => remote.finish_close(),
        }
    }
    pub fn commit_native_installation(&self) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => {
                local.commit_native_installation();
                Ok(())
            }
            Owner::Remote(remote) => remote.commit_installation(),
        }
    }
    pub fn native_continuity(&self) -> chat::NativeContinuity {
        match &self.0 {
            Owner::Local(local) => local.native_continuity(),
            Owner::Remote(remote) => remote.state().native_continuity.clone(),
        }
    }
    /// Confirm that this exact app-server supports the update close scope.
    #[cfg(target_os = "macos")]
    pub fn verify_update_release(&self) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => local.verify_update_release(),
            Owner::Remote(_) => {
                Err("Only a local native holder can prepare an update release".into())
            }
        }
    }

    /// Ask whether preparing could release this conversation's app-server
    /// ([`Self::verify_update_release`]) without waiting for the answer.
    /// `Err` is a remote owner's definite refusal.
    #[cfg(target_os = "macos")]
    pub fn ask_update_release(&self) -> Result<Option<super::UpdateRelease>, String> {
        match &self.0 {
            Owner::Local(local) => Ok(local.ask_update_release()),
            Owner::Remote(_) => {
                Err("Only a local native holder can prepare an update release".into())
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub fn commit_update_release(&self) {
        if let Owner::Local(local) = &self.0 {
            local.commit_update_release();
        }
    }

    pub fn preserve_for_restart(&self) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => local.preserve_for_restart(),
            Owner::Remote(remote) => remote.preserve(),
        }
    }
    /// Ends waits to admit new inputs on a retained helper attachment, as when
    /// this daemon hands over to a successor, so callers already waiting hear
    /// that nothing was sent before the connection closes.
    pub fn stop_waiting_for_input(&self) {
        if let Owner::Remote(remote) = &self.0 {
            remote.stop_waiting_for_input();
        }
    }
    /// Decides, before any close, whether it leaves running the work the
    /// provider had already detached from itself, such as a server a command
    /// started with `nohup`. Closes that have not decided stop it.
    pub fn decide_detached_work(&self, detached: crate::daemon::owned_children::DetachedWork) {
        match &self.0 {
            Owner::Local(local) => local.decide_detached_work(detached),
            Owner::Remote(remote) => remote.decide_detached_work(detached),
        }
    }
    /// Says, before a close, who closes the conversation, so that a turn the
    /// close stops says who stopped it. Without it, the turn says no one did.
    pub fn decide_close_cause(&self, by: crate::chat::StopCause) {
        match &self.0 {
            Owner::Local(local) => local.decide_close_cause(by),
            Owner::Remote(remote) => remote.decide_close_cause(by),
        }
    }
    /// Whether a retained conversation has ended with nobody having closed it,
    /// as when its provider exits by itself. Its helper still runs, and has
    /// published nothing of how the conversation ended.
    pub fn awaits_close(&self) -> bool {
        match &self.0 {
            Owner::Local(_) => false,
            Owner::Remote(remote) => remote.awaits_close(),
        }
    }
    pub fn close_for_resume(&self) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => local.close_for_resume(),
            Owner::Remote(remote) => remote.close(),
        }
    }
    pub fn close(&self) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => local.close(),
            Owner::Remote(remote) => remote.close(),
        }
    }
    /// Admits a reviewed answer without waiting on the actor. The returned
    /// delivery must run after admission ends: it sends a retained input and
    /// waits for the actor's reply.
    pub fn prepare_reviewed(
        &self,
        review: crate::chat::ReviewedAnswer,
    ) -> Result<Box<dyn FnOnce() -> Result<(), Rejection>>, Rejection> {
        match &self.0 {
            Owner::Local(actor) => Ok(Box::new(actor.enqueue_reviewed(review)?)),
            Owner::Remote(actor) => Ok(Box::new(actor.reserve_reviewed(review)?)),
        }
    }
    /// Adds `note`, which cagents wrote itself, to the conversation. It starts
    /// no work, and the agent isn't told of it.
    pub fn note(&self, note: crate::chat::Item) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.note(note),
            Owner::Remote(remote) => remote.note(note),
        }
    }
    /// Answers the person's answer from outside the conversation only while
    /// its request is pending as they read it; see
    /// [`crate::chat::PendingAnswer`].
    pub fn answer_pending(&self, answer: crate::chat::PendingAnswer) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.answer_pending(answer),
            Owner::Remote(remote) => remote.answer_pending(answer),
        }
    }
    /// Answers as an agent, or as someone who can't be told from one: refused
    /// with [`crate::chat::PERSON_ONLY`] where only a person may answer, and
    /// with [`crate::chat::REVIEW_LASTING`] for an answer that lasts past its
    /// request, checked by the provider actor itself. The caller reads the
    /// request first too, so either refuses.
    pub fn answer_by_agent(&self, command: Command) -> Result<(), Rejection> {
        match &self.0 {
            Owner::Local(local) => local.answer_by_agent(command),
            Owner::Remote(remote) => remote.answer_by_agent(command),
        }
    }
    /// As [`Self::answer_by_agent`], and only to turn the request down.
    pub fn decline_answer(&self, command: Command) -> Result<(), String> {
        match &self.0 {
            Owner::Local(local) => local.decline_answer(command),
            Owner::Remote(remote) => remote.decline_answer(command),
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn conversation_title(&self) -> Result<(Option<String>, Option<String>), TitleUnavailable> {
        match &self.0 {
            Owner::Local(local) => local.conversation_title(),
            Owner::Remote(remote) => remote.conversation_title(),
        }
    }
    pub fn conversation_naming(&self) -> Result<super::ConversationNaming, TitleUnavailable> {
        match &self.0 {
            Owner::Local(local) => local.conversation_naming(),
            Owner::Remote(remote) => remote.conversation_naming(),
        }
    }
    /// Recreate the publication after a local worker lost its transport.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_detached_native_holder(&self, holder: chat::native_holder::Holder) {
        use std::sync::atomic::Ordering;

        let Owner::Local(local) = &self.0 else {
            panic!("detached Codex holder fixture requires a local actor");
        };
        assert!(local.is_completed());
        assert!(local.0.worker.lock().unwrap().thread.is_none());
        assert!(holder.is_durable());
        let mut detached = local.0.detached_native.lock().unwrap();
        assert!(detached.is_none());
        *detached = Some(holder.preserve());
        *local.0.failure.lock().unwrap() = Some("Lost the provider transport".into());
        local.0.native_installed.store(true, Ordering::Release);
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture_retained_native_holder(
        &self,
        holder: chat::native_holder::Holder,
        reason: String,
    ) {
        match &self.0 {
            Owner::Local(local) => local.fixture_retained_native_holder(holder, reason),
            Owner::Remote(_) => panic!("local Codex holder fixture requires a local actor"),
        }
    }
}
impl chat::protocol::LaunchCleanup for Handle {
    fn cleanup(&self) -> Result<chat::protocol::LaunchOutcome, String> {
        match &self.0 {
            Owner::Local(local) => local.cleanup(),
            Owner::Remote(remote) => remote.cleanup(),
        }
    }
}
pub(super) fn mailbox_command(text: String) -> Command {
    courier_command(text, CourierEntry::Prompt)
}

pub(super) fn courier_command(text: String, entry: CourierEntry) -> Command {
    Command::Prompt {
        text,
        attachments: Vec::new(),
        mode: match entry {
            CourierEntry::Prompt => crate::chat::PromptMode::Send,
            CourierEntry::Steer => crate::chat::PromptMode::Steer,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_waiting_retained_actor_offers_no_scoped_parent_stop() {
        let handle = Handle::fixture_waiting_remote();
        assert!(!handle.is_idle());
        assert!(handle.interactive_turn().is_none());
    }

    #[test]
    fn a_retained_actor_offers_its_turn_only_when_its_helper_can_stop_just_that_one() {
        let remote = RemoteActor::fixture();
        let handle = Handle(Owner::Remote(remote.clone()));
        assert!(handle.interactive_turn().is_none(), "no turn is under way");
        remote.begin_turn_fixture(7, false);
        assert!(
            handle.interactive_turn().is_none(),
            "an older helper's stop reaches whatever turn runs by then"
        );
        remote.begin_turn_fixture(7, true);
        let turn = handle.interactive_turn().unwrap();
        assert_eq!(turn.generation, 7);
        // Another actor took the conversation over, so that turn is gone.
        let other = Handle(Owner::Remote(RemoteActor::fixture()));
        assert!(!other.same_actor(&handle));
        other
            .interrupt_interactive_turn(&turn, Some(crate::chat::StopCause::Person))
            .unwrap();
    }

    #[test]
    fn attachment_identity_distinguishes_new_proxy_epochs_of_the_same_actor() {
        let remote = RemoteActor::fixture();
        let distinct = remote.distinct_attachment_fixture();
        assert_eq!(remote.identity(), distinct.identity());
        let handle = Handle(Owner::Remote(remote));
        let clone = handle.clone();
        let next = Handle(Owner::Remote(distinct));
        assert!(handle.same_actor(&next));
        assert!(handle.same_attachment(&clone));
        assert!(!handle.same_attachment(&next));
    }
    #[test]
    fn remote_ownership_is_authoritative_even_when_completion_is_cached() {
        let remote = RemoteActor::completed_failure_fixture();
        let handle = Handle(Owner::Remote(remote));
        assert!(handle.is_completed());
        assert!(handle.failure().is_some());
        assert!(handle.owns_work());
        assert!(!handle.provider_confirmed_stopped());
        assert!(Handle::fixture_ended_remote().provider_confirmed_stopped());
    }
}
