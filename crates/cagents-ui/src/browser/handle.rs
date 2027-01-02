use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use cagents_browser::protocol::Secret;
use cosmic::iced::keyboard::key::Physical as PhysicalKey;
use crossbeam_channel::{Receiver, Sender};
use url::Url;

use super::{
    BrowserError, BrowserEvent, BrowserInput, BrowserMouseButton, BrowserRestoreState, ButtonState,
    DelegateRequest, DelegateRequestId, PhysicalViewport, SurfacePlacement, TouchState, engine,
    subsurface::{SubsurfacePosition, WaylandSubsurfaceFactory},
};

const COMMAND_CAPACITY: usize = 64;
// Count dispatches, so mixed input cannot queue more engine work than a burst
// of keys. Keep navigation and replies on their own budget.
const INPUT_COMMAND_CAPACITY: usize = 64;
// Give other cards and engine wakeups a turn between batches.
const KEY_BATCH_SIZE: usize = 32;
const EVENT_CAPACITY: usize = 128;
const CRITICAL_EVENT_RESERVE: usize = 8;
static EVENT_SOURCE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(crate) enum Command {
    Import(super::ImportRequest),
    /// Wakes the browser client so it notices that an active import's cancel
    /// flag has been set without polling (#8095).
    CancelImport,
    /// The person was offered the import the engine asked for.
    ImportOffered,
    Navigate(Url),
    /// As [`Command::Navigate`], after forgetting what an agent may have left
    /// for the new address: see [`BrowserHandle::navigate_fresh`].
    FreshNavigate(Url),
    Back,
    Forward,
    /// See [`BrowserHandle::follow_page`].
    Follow {
        url: Url,
        history: Vec<Url>,
        current: usize,
    },
    Reload,
    /// See [`BrowserHandle::reload_past_cache`].
    ReloadPastCache,
    /// See [`BrowserHandle::reload_fresh`].
    FreshReload,
    /// See [`BrowserHandle::open_anew`].
    OpenAnew {
        kept: Sender<()>,
    },
    /// See [`BrowserHandle::take_page`].
    Take,
    Stop,
    Find {
        text: String,
        match_case: bool,
        forward: bool,
        next: bool,
    },
    StopFinding,
    /// Zooms the page by this many steps, or back to its own size.
    Zoom(i8),
    AnswerDialog {
        id: u64,
        accept: bool,
        text: Option<String>,
        silence: bool,
    },
    SignIn {
        id: u64,
        name: Secret,
        password: Secret,
    },
    Hibernate,
    Restore,
    Input(BrowserInput),
    Keys(Vec<BrowserInput>),
    ClipboardText {
        id: DelegateRequestId,
        result: Result<String, String>,
    },
    /// What the person chose from the page's context menu `id`.
    ContextMenu {
        id: u64,
        command: super::ContextMenuCommand,
    },
    /// Fetches an agent pane's PDF inside the CEF host using the pane's own
    /// request context.
    FetchPdf {
        job: u64,
        url: String,
        user_agent: String,
        path: PathBuf,
        max_bytes: Option<u64>,
    },
    /// Cancels an active host-side PDF fetch.
    CancelPdfFetch {
        job: u64,
    },
    WakeCoalesced,
}

#[derive(Debug, Default)]
pub(crate) struct CoalescedCommands {
    /// Full physical size the browser renders this card at, clip or no clip.
    pub viewport: Option<PhysicalViewport>,
    /// Where the child surface sits and which part of that buffer it presents.
    pub placement: Option<SurfacePlacement>,
    pub scale_factor: Option<f32>,
    /// Application-owned hibernate/restore policy; see [`BrowserHandle::set_visible`].
    pub residency: Option<bool>,
    /// Widget-owned real geometry; see [`BrowserHandle::set_presented`].
    pub presented: Option<bool>,
    pub focused: Option<bool>,
    /// Whether an agent controls the pane; see [`BrowserHandle::set_driven`].
    pub driven: Option<bool>,
    pub pointer_motion: Option<BrowserInput>,
    pub wheel: Option<BrowserInput>,
}

#[derive(Debug)]
pub(crate) struct CommandMailbox {
    ready_tx: Sender<()>,
    ready_rx: Receiver<()>,
    pending: Mutex<PendingCommands>,
    shutdown_requested: AtomicBool,
    /// Set by the engine once this card can never be serviced again: it was
    /// closed, or the engine thread unwound out from under it. Commands then
    /// fail loudly instead of accumulating in a queue that has no reader.
    engine_gone: AtomicBool,
    /// Also called whenever the receiver becomes ready, for an engine that
    /// waits on file descriptors rather than on channels.
    waker: OnceLock<Waker>,
    /// Where the card's child surface sits, which the UI thread sets itself
    /// rather than queueing for the engine.
    position: Arc<SubsurfacePosition>,
}

/// Wakes an engine's loop.
pub(crate) struct Waker(pub Box<dyn Fn() + Send + Sync>);

impl std::fmt::Debug for Waker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Waker")
    }
}

#[derive(Debug, Default)]
struct PendingCommands {
    // One FIFO keeps discrete input in order with clicks, navigation and the
    // wake for coalesced state, even though they have separate capacity limits.
    queue: VecDeque<Command>,
    commands: usize,
    inputs: usize,
    // Each admitted press reserves one input dispatch for its release, even
    // after the engine takes the press. Queued dispatches and reservations
    // together fit in INPUT_COMMAND_CAPACITY.
    pressed: HashSet<PressedInput>,
    // Keep the last abandoned capture's identities for real releases that
    // arrive after refocus. They no longer reserve dispatches.
    abandoned: HashSet<PressedInput>,
    coalesced: Option<CoalescedCommands>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PressedInput {
    Key(PhysicalKey),
    Mouse(BrowserMouseButton),
    Touch(i32),
}

impl PendingCommands {
    fn admit_input(&mut self, input: &BrowserInput, needs_dispatch: bool) -> bool {
        let used = self.inputs + self.pressed.len() + usize::from(needs_dispatch);
        let (identity, state) = match *input {
            BrowserInput::Key {
                state,
                physical_key,
                repeat,
                ..
            } => {
                let identity = PressedInput::Key(physical_key);
                if state == ButtonState::Pressed && repeat {
                    return used <= INPUT_COMMAND_CAPACITY && self.pressed.contains(&identity);
                }
                (identity, state)
            }
            BrowserInput::MouseButton { state, button, .. } => (PressedInput::Mouse(button), state),
            BrowserInput::Touch { state, id, .. } => {
                let identity = PressedInput::Touch(id);
                match state {
                    TouchState::Down => (identity, ButtonState::Pressed),
                    TouchState::Up | TouchState::Cancel => (identity, ButtonState::Released),
                    TouchState::Move => {
                        return used <= INPUT_COMMAND_CAPACITY && self.pressed.contains(&identity);
                    }
                }
            }
            _ => return used <= INPUT_COMMAND_CAPACITY,
        };

        match state {
            ButtonState::Pressed => {
                self.abandoned.remove(&identity);
                used < INPUT_COMMAND_CAPACITY && self.pressed.insert(identity)
            }
            ButtonState::Released => {
                self.pressed.remove(&identity)
                    || (self.abandoned.remove(&identity) && used <= INPUT_COMMAND_CAPACITY)
            }
        }
    }

    fn abandon_input(&mut self) {
        if !self.pressed.is_empty() {
            std::mem::swap(&mut self.pressed, &mut self.abandoned);
            self.pressed.clear();
        }
    }
}

impl CommandMailbox {
    pub(crate) fn new() -> Arc<Self> {
        let (ready_tx, ready_rx) = crossbeam_channel::bounded(1);
        Arc::new(Self {
            ready_tx,
            ready_rx,
            pending: Mutex::new(PendingCommands::default()),
            shutdown_requested: AtomicBool::new(false),
            engine_gone: AtomicBool::new(false),
            waker: OnceLock::new(),
            position: Arc::default(),
        })
    }

    /// Where the card's child surface sits in its window.
    pub(crate) fn position(&self) -> &Arc<SubsurfacePosition> {
        &self.position
    }

    /// Calls `waker` from now on whenever this card has new work. An engine
    /// sets it once, when it takes the card.
    pub(crate) fn set_waker(&self, waker: Waker) {
        let _ = self.waker.set(waker);
        // Work queued before the waker existed still needs a turn.
        self.wake();
    }

    fn wake(&self) {
        if let Some(Waker(wake)) = self.waker.get() {
            wake();
        }
    }

    /// What the engine selects on to learn that this card has work.
    #[cfg(test)]
    pub(crate) fn receiver(&self) -> &Receiver<()> {
        &self.ready_rx
    }

    pub(crate) fn try_recv(&self) -> Option<Command> {
        let mut pending = self.pending();
        let command = pending.queue.pop_front();
        match &command {
            Some(Command::Keys(_) | Command::Input(_)) => pending.inputs -= 1,
            Some(Command::WakeCoalesced) | None => {}
            Some(_) => pending.commands -= 1,
        }
        if pending.queue.is_empty() {
            // Keep the receiver ready until the last command has been taken.
            // Clearing and publishing readiness use the same queue lock.
            let _ = self.ready_rx.try_recv();
        }
        command
    }

    pub(crate) fn send(&self, command: Command) -> Result<(), BrowserError> {
        self.check_live()?;
        let mut pending = self.pending();
        if pending.commands == COMMAND_CAPACITY {
            return Err(BrowserError::CommandQueueFull);
        }
        pending.commands += 1;
        self.enqueue(&mut pending, command);
        Ok(())
    }

    fn send_input(&self, input: BrowserInput) -> Result<(), BrowserError> {
        self.check_live()?;
        let mut pending = self.pending();
        let is_key = matches!(input, BrowserInput::Key { .. });
        let append_key = matches!(pending.queue.back(), Some(Command::Keys(keys)) if is_key && keys.len() < KEY_BATCH_SIZE);
        // Motion may replace the preceding motion of the same contact. Keep
        // it in the FIFO so it cannot overtake the contact's Down or Up.
        let replace_touch_motion = matches!(
            (&input, pending.queue.back()),
            (
                BrowserInput::Touch { state: TouchState::Move, id, .. },
                Some(Command::Input(BrowserInput::Touch { state: TouchState::Move, id: queued_id, .. }))
            ) if id == queued_id
        );
        if !pending.admit_input(&input, !(append_key || replace_touch_motion)) {
            drop(pending);
            tracing::debug!("dropped browser input");
            return Ok(());
        }
        if append_key && let Some(Command::Keys(keys)) = pending.queue.back_mut() {
            keys.push(input);
            return Ok(());
        }

        if replace_touch_motion && let Some(command) = pending.queue.back_mut() {
            *command = Command::Input(input);
            return Ok(());
        }

        pending.inputs += 1;
        let command = if is_key {
            Command::Keys(vec![input])
        } else {
            Command::Input(input)
        };
        self.enqueue(&mut pending, command);
        Ok(())
    }

    pub(crate) fn update_coalesced(
        &self,
        update: impl FnOnce(&mut CoalescedCommands),
    ) -> Result<(), BrowserError> {
        self.check_live()?;
        let mut pending = self.pending();
        self.coalesce(&mut pending, update);
        Ok(())
    }

    fn coalesce(&self, pending: &mut PendingCommands, update: impl FnOnce(&mut CoalescedCommands)) {
        if pending.coalesced.is_none() {
            self.enqueue(pending, Command::WakeCoalesced);
        }
        update(
            pending
                .coalesced
                .get_or_insert_with(CoalescedCommands::default),
        );
    }

    fn update_capture(
        &self,
        active: bool,
        update: impl FnOnce(&mut CoalescedCommands),
    ) -> Result<(), BrowserError> {
        self.check_live()?;
        let mut pending = self.pending();
        if !active {
            pending.abandon_input();
        }
        self.coalesce(&mut pending, update);
        Ok(())
    }

    pub(crate) fn drain_coalesced(&self) -> CoalescedCommands {
        self.pending().coalesced.take().unwrap_or_default()
    }

    fn enqueue(&self, pending: &mut PendingCommands, command: Command) {
        let was_empty = pending.queue.is_empty();
        pending.queue.push_back(command);
        if was_empty {
            let _ = self.ready_tx.try_send(());
            self.wake();
        }
    }

    pub(crate) fn request_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        // The engine checks the flag after every dispatch, including a wake
        // with an empty queue.
        let _ = self.ready_tx.try_send(());
        self.wake();
    }

    pub(crate) fn shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::Acquire)
    }

    /// Marks this card unserviceable, which the engine does after releasing it -
    /// including while unwinding from a panic. Every later call through the
    /// handle then reports [`BrowserError::ThreadStopped`] instead of silently
    /// queueing into a channel nobody will ever read again.
    pub(crate) fn mark_engine_gone(&self) {
        self.engine_gone.store(true, Ordering::Release);
    }

    fn check_live(&self) -> Result<(), BrowserError> {
        if self.engine_gone.load(Ordering::Acquire) {
            return Err(BrowserError::ThreadStopped);
        }
        Ok(())
    }

    // Do not escalate a panicking producer into a failure of the engine that
    // serves every card.
    fn pending(&self) -> std::sync::MutexGuard<'_, PendingCommands> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventKind {
    Url,
    History,
    Title,
    Found,
    Zoomed,
    Dialog,
    Scroll,
    Load,
    Focus,
    InputMethod,
    Cursor,
    Error,
    ClipboardMutation,
    PrimarySelection,
    Ready,
    Crashed,
    Waiting,
    Followed,
    Elsewhere,
    Closed,
    Lifecycle,
    Refused,
    AgentConnected,
    /// Progress of one agent PDF fetch.
    PdfFetch(u64),
}

fn supersedable_kind(event: &BrowserEvent) -> Option<EventKind> {
    match event {
        BrowserEvent::UrlChanged(_) => Some(EventKind::Url),
        BrowserEvent::HistoryChanged { .. } => Some(EventKind::History),
        BrowserEvent::TitleChanged(_) => Some(EventKind::Title),
        BrowserEvent::Found { .. } => Some(EventKind::Found),
        BrowserEvent::Zoomed(_) => Some(EventKind::Zoomed),
        BrowserEvent::Dialog(_) => Some(EventKind::Dialog),
        BrowserEvent::ScrollChanged { .. } => Some(EventKind::Scroll),
        BrowserEvent::LoadStateChanged(_) => Some(EventKind::Load),
        BrowserEvent::FocusChanged(_) => Some(EventKind::Focus),
        BrowserEvent::InputMethod(_) => Some(EventKind::InputMethod),
        BrowserEvent::CursorChanged(_) => Some(EventKind::Cursor),
        BrowserEvent::Error(_) => Some(EventKind::Error),
        BrowserEvent::Refused { .. } => Some(EventKind::Refused),
        BrowserEvent::AgentConnected(_) => Some(EventKind::AgentConnected),
        BrowserEvent::PdfFetch { job, update } if !update.is_edge() => {
            Some(EventKind::PdfFetch(*job))
        }
        BrowserEvent::Delegate(DelegateRequest::ClipboardWrite { primary: true, .. }) => {
            Some(EventKind::PrimarySelection)
        }
        BrowserEvent::Delegate(
            DelegateRequest::ClipboardClear | DelegateRequest::ClipboardWrite { .. },
        ) => Some(EventKind::ClipboardMutation),
        BrowserEvent::Ready { .. } => Some(EventKind::Ready),
        BrowserEvent::Crashed { .. }
        | BrowserEvent::Unreached { .. }
        | BrowserEvent::Hung { .. } => Some(EventKind::Crashed),
        BrowserEvent::Waiting(_) => Some(EventKind::Waiting),
        BrowserEvent::Followed => Some(EventKind::Followed),
        BrowserEvent::Elsewhere(_) => Some(EventKind::Elsewhere),
        BrowserEvent::ClosedByContent => Some(EventKind::Closed),
        BrowserEvent::LifecycleChanged(_) => Some(EventKind::Lifecycle),
        _ => None,
    }
}

/// Whether it says which page the pane shows, of which the window always gets
/// the latest: each kind has one slot, beyond the queue's capacity.
fn names_page(event: &BrowserEvent) -> bool {
    matches!(
        event,
        BrowserEvent::UrlChanged(_) | BrowserEvent::HistoryChanged { .. }
    )
}

fn is_critical(event: &BrowserEvent) -> bool {
    matches!(
        event,
        BrowserEvent::Ready { .. }
            | BrowserEvent::Unsandboxed(_)
            | BrowserEvent::CookiesWithoutKeyring
            | BrowserEvent::Crashed { .. }
            | BrowserEvent::Unreached { .. }
            | BrowserEvent::Hung { .. }
            | BrowserEvent::Waiting(_)
            | BrowserEvent::Followed
            | BrowserEvent::Elsewhere(_)
            | BrowserEvent::ClosedByContent
            // The page waits until it is answered.
            | BrowserEvent::Dialog(_)
            | BrowserEvent::LifecycleChanged(_)
    )
}

#[derive(Debug)]
pub(crate) struct EventBus {
    id: u64,
    queue: Mutex<VecDeque<BrowserEvent>>,
    wake_tx: async_channel::Sender<()>,
    wake_rx: async_channel::Receiver<()>,
}

impl EventBus {
    pub(crate) fn new() -> Arc<Self> {
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        Arc::new(Self {
            id: EVENT_SOURCE_ID.fetch_add(1, Ordering::Relaxed),
            queue: Mutex::new(VecDeque::with_capacity(EVENT_CAPACITY)),
            wake_tx,
            wake_rx,
        })
    }

    /// Publishes without blocking the browser thread. Replaceable state is
    /// coalesced by semantic kind. Lifecycle edges have dedicated reserved
    /// capacity, while callers of rejectable delegate requests can use the
    /// return value to complete the request immediately when regular capacity
    /// is full.
    pub(crate) fn semantic(&self, event: BrowserEvent) -> bool {
        let supersedable = supersedable_kind(&event);
        let critical = is_critical(&event);
        let mut queue = self.queue();

        if let Some(kind) = supersedable
            && let Some(index) = queue
                .iter()
                .position(|queued| supersedable_kind(queued) == Some(kind))
        {
            queue[index] = event;
            drop(queue);
            let _ = self.wake_tx.try_send(());
            return true;
        }

        // Nor is a PDF fetch's terminal edge ever dropped: its viewer would
        // otherwise stay loading forever.
        if names_page(&event)
            || matches!(&event, BrowserEvent::PdfFetch { update, .. } if update.is_edge())
        {
            queue.push_back(event);
            drop(queue);
            let _ = self.wake_tx.try_send(());
            return true;
        }

        let bounded = || queue.iter().filter(|queued| !names_page(queued));
        let count = bounded().count();
        let regular_count = bounded().filter(|queued| !is_critical(queued)).count();
        let has_capacity = count < EVENT_CAPACITY
            && (critical || regular_count < EVENT_CAPACITY - CRITICAL_EVENT_RESERVE);
        if !has_capacity {
            if let Some(index) = queue.iter().position(|queued| {
                !is_critical(queued) && !names_page(queued) && supersedable_kind(queued).is_some()
            }) {
                queue.remove(index);
            } else {
                return false;
            }
        }

        queue.push_back(event);
        drop(queue);
        // The one-place notifier is an edge, not an event store. Its bounded
        // fullness coalesces any number of queue publications into one wake.
        let _ = self.wake_tx.try_send(());
        true
    }

    pub(crate) fn try_recv(&self) -> Result<BrowserEvent, async_channel::TryRecvError> {
        self.queue()
            .pop_front()
            .ok_or(async_channel::TryRecvError::Empty)
    }

    async fn recv(&self) -> Option<BrowserEvent> {
        loop {
            let event = self.queue().pop_front();
            if event.is_some() {
                return event;
            }
            self.wake_rx.recv().await.ok()?;
        }
    }

    /// Locks the event queue, ignoring poisoning.
    ///
    /// This bus is the *only* channel through which a card reports a fatal
    /// error, and the engine publishes on it while unwinding from a panic. A
    /// poisoned lock therefore must not be fatal twice over: panicking here
    /// would replace the crash report with a second panic (and, inside a drop
    /// during unwind, an abort). A `VecDeque` of events cannot be left
    /// half-updated by a panic, so recovering the guard is sound.
    fn queue(&self) -> std::sync::MutexGuard<'_, VecDeque<BrowserEvent>> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    fn queued_len(&self) -> usize {
        self.queue().len()
    }
}

#[derive(Clone)]
struct SubscriptionSource(Arc<EventBus>);

impl PartialEq for SubscriptionSource {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

impl Eq for SubscriptionSource {}

impl std::hash::Hash for SubscriptionSource {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0.id, state);
    }
}

fn event_stream(
    source: &SubscriptionSource,
) -> Pin<Box<dyn cosmic::iced::futures::Stream<Item = BrowserEvent> + Send + 'static>> {
    Box::pin(cosmic::iced::futures::stream::unfold(
        source.0.clone(),
        |events| async move { events.recv().await.map(|event| (event, events)) },
    ))
}

pub struct BrowserHandle {
    pub(crate) mailbox: Arc<CommandMailbox>,
    events: Arc<EventBus>,
    /// Teardown barrier. Nothing is ever sent on it; the engine thread holds
    /// the paired sender for as long as this card owns any engine or Wayland
    /// resource, so a `recv` here returns exactly when they are all destroyed.
    teardown: Option<Receiver<()>>,
}

#[cfg(all(test, feature = "browser-protocol-fixture"))]
type RecordedSpawns = std::rc::Rc<std::cell::RefCell<Vec<RecordedSpawn>>>;

/// What one spawn asked for: the page, the agent profile, and whether it
/// was visible.
#[cfg(all(test, feature = "browser-protocol-fixture"))]
pub(crate) type RecordedSpawn = (BrowserRestoreState, Option<super::Profile>, bool);

#[cfg(all(test, feature = "browser-protocol-fixture"))]
thread_local! {
    static SPAWN_FIXTURE: std::cell::RefCell<Option<RecordedSpawns>> = const { std::cell::RefCell::new(None) };
}

/// Records admission at the engine boundary without starting a browser or a window.
#[cfg(all(test, feature = "browser-protocol-fixture"))]
pub(crate) struct SpawnFixture(RecordedSpawns);

#[cfg(all(test, feature = "browser-protocol-fixture"))]
impl SpawnFixture {
    pub(crate) fn spawns(&self) -> Vec<RecordedSpawn> {
        self.0.borrow().clone()
    }
}

#[cfg(all(test, feature = "browser-protocol-fixture"))]
impl Drop for SpawnFixture {
    fn drop(&mut self) {
        SPAWN_FIXTURE.with(|active| *active.borrow_mut() = None);
    }
}

impl std::fmt::Debug for BrowserHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserHandle")
            .finish_non_exhaustive()
    }
}

impl BrowserHandle {
    #[cfg(all(test, feature = "browser-protocol-fixture"))]
    pub(crate) fn record_spawns() -> SpawnFixture {
        let spawns = std::rc::Rc::default();
        SPAWN_FIXTURE.with(|active| {
            let mut active = active.borrow_mut();
            assert!(active.is_none(), "browser spawn fixture already active");
            *active = Some(std::rc::Rc::clone(&spawns));
        });
        SpawnFixture(spawns)
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self {
            mailbox: CommandMailbox::new(),
            events: EventBus::new(),
            teardown: None,
        }
    }

    pub fn import_cookies(&self, request: super::ImportRequest) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Import(request))
    }

    /// Wakes the browser client thread to observe import cancellation (#8095).
    pub fn cancel_import(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::CancelImport)
    }

    /// Says the person was offered the import [`BrowserEvent::OfferImport`]
    /// asked for, so the profile doesn't ask again.
    ///
    /// [`BrowserEvent::OfferImport`]: super::BrowserEvent::OfferImport
    pub fn import_offered(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::ImportOffered)
    }
    /// Registers a browser card on the selected engine's thread, starting that
    /// thread if it is not already running.
    ///
    /// `agent` names the agent's pane this is, whose page runs in the
    /// agent's profile, apart from the person's. `window` is the window a
    /// page opened that the card shows.
    pub fn spawn(
        restore: BrowserRestoreState,
        agent: Option<super::AgentPane>,
        window: Option<super::PageWindow>,
        visible: bool,
        subsurface: Option<Arc<dyn WaylandSubsurfaceFactory>>,
    ) -> Result<Self, BrowserError> {
        match subsurface.as_ref().map(|factory| factory.availability()) {
            Some(super::CapabilityProbe::Available) => {}
            Some(super::CapabilityProbe::Unavailable(reason)) => {
                return Err(BrowserError::Capability(reason));
            }
            _ => {
                return Err(BrowserError::Capability(
                    crate::capability::BrowserUnavailable::ParentUnavailable,
                ));
            }
        }
        #[cfg(all(test, feature = "browser-protocol-fixture"))]
        if let Some(spawns) = SPAWN_FIXTURE.with(|active| active.borrow().clone()) {
            let profile = agent.map(|agent| agent.profile);
            spawns.borrow_mut().push((restore, profile, visible));
            return Ok(Self::fixture());
        }
        let mailbox = CommandMailbox::new();
        let events = EventBus::new();
        let (teardown, teardown_done) = crossbeam_channel::bounded(0);
        let registration = engine::Registration {
            mailbox: mailbox.clone(),
            events: events.clone(),
            restore,
            visible,
            subsurface_factory: subsurface,
            window,
            teardown,
        };
        engine::register(registration, agent)?;
        Ok(Self {
            mailbox,
            events,
            teardown: Some(teardown_done),
        })
    }

    pub fn navigate(&self, url: Url) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Navigate(url))
    }

    pub fn back(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Back)
    }

    pub fn forward(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Forward)
    }

    pub fn reload(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Reload)
    }

    /// Reloads the page and all it loads from their servers, for a cached
    /// copy that is out of date.
    pub fn reload_past_cache(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::ReloadPastCache)
    }

    /// Reloads a page an agent ran scripts in, forgetting the service
    /// workers its origin has, which would outlive them, and loading past
    /// the cache.
    pub fn reload_fresh(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::FreshReload)
    }

    /// Goes to `url` from a page an agent ran scripts in, forgetting the
    /// service workers `url`'s origin has first, as
    /// [`BrowserHandle::reload_fresh`] does.
    pub fn navigate_fresh(&self, url: Url) -> Result<(), BrowserError> {
        self.mailbox.send(Command::FreshNavigate(url))
    }

    /// Loads the page again, as with new cookies, by opening its address anew,
    /// which never sends a form again. `kept` is told if it is left alone
    /// instead because that could lose something: the person did something in
    /// it, or a download or a window it opened needs it.
    pub fn open_anew(&self, kept: Sender<()>) -> Result<(), BrowserError> {
        self.mailbox.send(Command::OpenAnew { kept })
    }

    /// Another window went to `url` with the tab, entry `current` of
    /// `history`. A pane with no page open, or whose page is in another window,
    /// opens there, and answers with [`BrowserEvent::Followed`]; one that has a
    /// page keeps it.
    pub fn follow_page(
        &self,
        url: Url,
        history: Vec<Url>,
        current: usize,
    ) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Follow {
            url,
            history,
            current,
        })
    }

    /// Brings the page here from the window that has it: see
    /// [`BrowserEvent::Elsewhere`].
    pub fn take_page(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Take)
    }

    pub fn stop(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Stop)
    }

    /// Finds `text` in the page, or, as `next`, goes to the match after the
    /// selected one, or before it. Answered with [`BrowserEvent::Found`].
    pub fn find(
        &self,
        text: String,
        match_case: bool,
        forward: bool,
        next: bool,
    ) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Find {
            text,
            match_case,
            forward,
            next,
        })
    }

    pub fn stop_finding(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::StopFinding)
    }

    /// Shows the page one step larger (`1`) or smaller (`-1`), or at its own
    /// size (`0`). Answered with [`BrowserEvent::Zoomed`].
    pub fn zoom(&self, step: i8) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Zoom(step))
    }

    /// Answers the page's dialog `id`, which waits for it, with `text` for a
    /// prompt. To `silence` the page dismisses its later ones unseen.
    pub fn answer_dialog(
        &self,
        id: u64,
        accept: bool,
        text: Option<String>,
        silence: bool,
    ) -> Result<(), BrowserError> {
        self.mailbox.send(Command::AnswerDialog {
            id,
            accept,
            text,
            silence,
        })
    }

    /// Signs in to the server that asked, as the page's dialog `id` says.
    pub fn sign_in(&self, id: u64, name: Secret, password: Secret) -> Result<(), BrowserError> {
        self.mailbox.send(Command::SignIn { id, name, password })
    }

    /// What was sent to the servers that asked since this was last called.
    #[cfg(test)]
    pub(crate) fn sent_sign_ins(&self) -> Vec<(u64, String, String)> {
        std::iter::from_fn(|| self.mailbox.try_recv())
            .filter_map(|command| match command {
                Command::SignIn { id, name, password } => {
                    Some((id, name.as_str().into(), password.as_str().into()))
                }
                _ => None,
            })
            .collect()
    }

    /// The answers to dialogs sent to the page since this was last asked.
    #[cfg(test)]
    pub(crate) fn sent_dialog_answers(&self) -> Vec<(u64, bool, Option<String>, bool)> {
        std::iter::from_fn(|| self.mailbox.try_recv())
            .filter_map(|command| match command {
                Command::AnswerDialog {
                    id,
                    accept,
                    text,
                    silence,
                } => Some((id, accept, text, silence)),
                _ => None,
            })
            .collect()
    }

    /// Answers the page's context menu `id`, which waits for it.
    pub fn context_menu(
        &self,
        id: u64,
        command: super::ContextMenuCommand,
    ) -> Result<(), BrowserError> {
        self.mailbox.send(Command::ContextMenu { id, command })
    }

    /// Fetches an agent pane's PDF inside the CEF host into `path`.
    pub fn fetch_pdf(
        &self,
        job: u64,
        url: String,
        user_agent: String,
        path: PathBuf,
        max_bytes: Option<u64>,
    ) -> Result<(), BrowserError> {
        self.mailbox.send(Command::FetchPdf {
            job,
            url,
            user_agent,
            path,
            max_bytes,
        })
    }

    /// Cancels an active host-side PDF fetch.
    pub fn cancel_pdf_fetch(&self, job: u64) -> Result<(), BrowserError> {
        self.mailbox.send(Command::CancelPdfFetch { job })
    }

    /// The PDF fetch requests and cancellations sent to the page so far, in order.
    #[cfg(test)]
    pub(crate) fn sent_pdf_fetches(&self) -> Vec<(u64, Option<PathBuf>)> {
        std::iter::from_fn(|| self.mailbox.try_recv())
            .filter_map(|command| match command {
                Command::FetchPdf { job, path, .. } => Some((job, Some(path))),
                Command::CancelPdfFetch { job } => Some((job, None)),
                _ => None,
            })
            .collect()
    }

    /// What an import asked of the engine so far, in order.
    #[cfg(test)]
    pub(crate) fn sent_import_commands(&self) -> Vec<Command> {
        std::iter::from_fn(|| self.mailbox.try_recv())
            .filter(|command| {
                matches!(
                    command,
                    Command::Import(_) | Command::CancelImport | Command::OpenAnew { .. }
                )
            })
            .collect()
    }

    /// The context menu answers sent to the page so far, in order.
    #[cfg(test)]
    pub(crate) fn sent_context_menu_answers(&self) -> Vec<(u64, super::ContextMenuCommand)> {
        std::iter::from_fn(|| self.mailbox.try_recv())
            .filter_map(|command| match command {
                Command::ContextMenu { id, command } => Some((id, command)),
                _ => None,
            })
            .collect()
    }

    /// The clipboard answers sent to the page so far, in order.
    #[cfg(test)]
    pub(crate) fn sent_clipboard_answers(
        &self,
    ) -> Vec<(DelegateRequestId, Result<String, String>)> {
        std::iter::from_fn(|| self.mailbox.try_recv())
            .filter_map(|command| match command {
                Command::ClipboardText { id, result } => Some((id, result)),
                _ => None,
            })
            .collect()
    }

    /// Sets the full physical size the browser renders at, independently of
    /// how much of it is presented.
    pub fn resize(&self, viewport: PhysicalViewport) -> Result<(), BrowserError> {
        self.mailbox
            .update_coalesced(|state| state.viewport = Some(viewport))
    }

    /// Positions the native child surface and clips the region of `buffer` it
    /// presents. The browser keeps rendering the whole `buffer`, so panning a
    /// card past the edge of its clip crops the presented pixels without
    /// reflowing the page.
    ///
    /// Called on the UI thread before the frame that shows the placement: the
    /// position is sent from here, so that frame's commit applies it, and the
    /// engine sizes, clips and commits the child on its own thread. See
    /// [`SubsurfacePosition`].
    pub fn place(
        &self,
        buffer: PhysicalViewport,
        placement: SurfacePlacement,
    ) -> Result<(), BrowserError> {
        // First: the engine commits the child once it reads the placement,
        // and that commit must follow the position.
        self.mailbox
            .position()
            .place((placement.logical_x, placement.logical_y));
        self.mailbox.update_coalesced(|state| {
            state.viewport = Some(buffer);
            state.placement = Some(placement);
        })
    }

    pub fn set_scale_factor(&self, scale_factor: f32) -> Result<(), BrowserError> {
        self.mailbox
            .update_coalesced(|state| state.scale_factor = Some(scale_factor))
    }

    /// Whether the agent whose pane this is controls it, rather than the
    /// person. A driven pane stays open and rendering while off screen, and
    /// opens no input method, dialog or prompt on the person's desktop.
    pub fn set_driven(&self, driven: bool) -> Result<(), BrowserError> {
        self.mailbox
            .update_coalesced(|state| state.driven = Some(driven))
    }

    /// Application-layer residency: whether this card is allowed to hold live
    /// browser and Wayland resources at all.
    ///
    /// This is one of two independent inputs to the worker's effective
    /// visibility, and it is owned exclusively by the application's
    /// hibernate/restore policy. The other is
    /// [`set_presented`](Self::set_presented), owned by the widget. The worker
    /// runs the browser only while both are true, so neither owner can clobber
    /// the other's decision by writing last in a frame.
    pub fn set_visible(&self, visible: bool) -> Result<(), BrowserError> {
        self.mailbox
            .update_capture(visible, |state| state.residency = Some(visible))
    }

    /// Widget-layer presentation: whether any part of this card's rectangle
    /// survives iced's clip.
    ///
    /// Owned exclusively by [`BrowserWidget`](super::BrowserWidget), which
    /// derives it from real geometry. Partial clipping is expressed through
    /// [`place`](Self::place)'s source rectangle instead, so this only goes
    /// false when the card is entirely off screen or an application overlay
    /// must cover its native child surface.
    pub fn set_presented(&self, presented: bool) -> Result<(), BrowserError> {
        self.mailbox
            .update_coalesced(|state| state.presented = Some(presented))
    }

    pub fn set_focused(&self, focused: bool) -> Result<(), BrowserError> {
        self.mailbox
            .update_capture(focused, |state| state.focused = Some(focused))
    }

    /// Ends input capture before the widget has obtained model focus. No
    /// physical releases will be routed to this capture after an overlay wins.
    pub(crate) fn abandon_input(&self) {
        self.mailbox.pending().abandon_input();
    }

    /// A fresh shortcut starts a new sequence even though its press bypasses
    /// browser input, so its release cannot complete an abandoned press.
    pub(crate) fn shortcut_pressed(&self, key: PhysicalKey) {
        self.mailbox
            .pending()
            .abandoned
            .remove(&PressedInput::Key(key));
    }

    pub fn input(&self, input: BrowserInput) -> Result<(), BrowserError> {
        // Coalesce in one unit so switching between a mouse and touchpad
        // cannot discard the previous device's still-pending movement.
        let input = super::input::normalize_wheel(input);
        match input {
            BrowserInput::MouseMove { .. } | BrowserInput::DragFiles { at: Some(_) } => self
                .mailbox
                .update_coalesced(|state| state.pointer_motion = Some(input)),
            BrowserInput::Wheel { .. } => self.mailbox.update_coalesced(|state| {
                if let (
                    Some(BrowserInput::Wheel { x, y, unit, point }),
                    BrowserInput::Wheel {
                        x: nx,
                        y: ny,
                        unit: nunit,
                        point: npoint,
                    },
                ) = (&mut state.wheel, &input)
                    && *unit == *nunit
                {
                    *x += *nx;
                    *y += *ny;
                    *point = *npoint;
                } else {
                    state.wheel = Some(input);
                }
            }),
            _ => self.mailbox.send_input(input),
        }
    }

    pub fn hibernate(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Hibernate)
    }

    pub fn restore(&self) -> Result<(), BrowserError> {
        self.mailbox.send(Command::Restore)
    }

    pub(crate) fn event_source_id(&self) -> u64 {
        self.events.id
    }

    pub fn respond_clipboard(
        &self,
        id: DelegateRequestId,
        result: Result<String, String>,
    ) -> Result<(), BrowserError> {
        self.mailbox.send(Command::ClipboardText { id, result })
    }

    pub fn drain_events(&self) -> Vec<BrowserEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            events.push(event);
        }
        events
    }

    /// Event-driven integration with iced. Prefer this over polling
    /// [`drain_events`](Self::drain_events); the bounded channel wakes iced only
    /// when the browser produces a semantic event.
    pub fn subscription(&self) -> cosmic::iced::Subscription<BrowserEvent> {
        cosmic::iced::Subscription::run_with(SubscriptionSource(self.events.clone()), event_stream)
    }

    /// Requests shutdown without waiting for card teardown.
    pub fn request_shutdown(&self) {
        self.mailbox.request_shutdown();
    }

    /// Requests card shutdown and waits until every browser and Wayland
    /// resource owned by this card has been destroyed on the engine thread.
    ///
    /// Repeated calls are harmless. The engine drops this card's teardown
    /// sender only after its webview, rendering context and Wayland lease are
    /// gone, so the disconnect is the same barrier joining the card's own
    /// thread used to be. A defensive engine-thread check replaces the old
    /// refusal to join our own thread.
    ///
    /// The disconnect says nothing about *why* the card is gone - a panicking
    /// engine reports itself on the event bus as [`BrowserEvent::Crashed`],
    /// and every later command through this handle fails with
    /// [`BrowserError::ThreadStopped`].
    pub fn shutdown(&mut self) {
        self.request_shutdown();
        let Some(teardown) = self.teardown.take() else {
            return;
        };
        if engine::on_engine_thread() {
            return;
        }
        // Disconnection is the ordinary end of this wait: the engine drops
        // the sender only after this card's browser resources are gone.
        let _ = teardown.recv();
    }
}

impl Drop for BrowserHandle {
    fn drop(&mut self) {
        // Dropping a live handle is a safety boundary: the worker may hold
        // copied raw Wayland handles, so detaching it would let those handles
        // outlive their parent window.
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resize_and_pointer_storms_are_coalesced() {
        let mailbox = CommandMailbox::new();
        for n in 1..=1000 {
            mailbox
                .update_coalesced(|commands| {
                    commands.viewport = Some(PhysicalViewport::new(n, n + 1));
                    commands.pointer_motion = Some(BrowserInput::MouseMove {
                        point: super::super::DevicePoint {
                            x: f64::from(n),
                            y: f64::from(n + 1),
                        },
                    });
                })
                .unwrap();
        }
        assert!(matches!(mailbox.try_recv(), Some(Command::WakeCoalesced)));
        assert!(mailbox.try_recv().is_none());
        let commands = mailbox.drain_coalesced();
        assert_eq!(commands.viewport, Some(PhysicalViewport::new(1000, 1001)));
        assert!(matches!(
            commands.pointer_motion,
            Some(BrowserInput::MouseMove { point }) if point.x == 1000.0 && point.y == 1001.0
        ));
    }

    fn fill_queue(mailbox: &CommandMailbox) {
        while mailbox.send(Command::Reload).is_ok() {}
        assert!(matches!(
            mailbox.send(Command::Reload),
            Err(BrowserError::CommandQueueFull)
        ));
    }

    /// Receives as the engine does until the queue is empty, returning the
    /// coalesced values every wake among those commands drained.
    fn engine_drain(mailbox: &CommandMailbox) -> Vec<CoalescedCommands> {
        std::iter::from_fn(|| mailbox.try_recv())
            .filter(|command| matches!(command, Command::WakeCoalesced))
            .map(|_| mailbox.drain_coalesced())
            .collect()
    }

    #[test]
    fn coalesced_updates_around_the_take_are_never_stranded() {
        let mailbox = CommandMailbox::new();
        mailbox
            .update_coalesced(|commands| commands.focused = Some(true))
            .unwrap();
        assert!(matches!(mailbox.try_recv(), Some(Command::WakeCoalesced)));
        assert!(mailbox.receiver().is_empty());
        // The engine has removed the wake but will still take its values.
        mailbox
            .update_coalesced(|commands| commands.focused = Some(false))
            .unwrap();
        assert!(mailbox.receiver().is_empty());
        assert_eq!(mailbox.drain_coalesced().focused, Some(false));
        mailbox
            .update_coalesced(|commands| commands.focused = Some(true))
            .unwrap();
        assert!(!mailbox.receiver().is_empty());
        let drained = engine_drain(&mailbox);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].focused, Some(true));
    }

    #[test]
    fn a_coalesced_update_against_a_full_queue_is_applied_without_another_producer() {
        let mailbox = CommandMailbox::new();
        fill_queue(&mailbox);
        mailbox
            .update_coalesced(|commands| commands.viewport = Some(PhysicalViewport::new(640, 480)))
            .unwrap();

        let drained = engine_drain(&mailbox);
        assert!(
            drained
                .iter()
                .any(|commands| commands.viewport == Some(PhysicalViewport::new(640, 480))),
            "the viewport waited for a producer that never came"
        );
    }

    fn key_event(index: usize) -> BrowserInput {
        BrowserInput::Key {
            state: if index.is_multiple_of(2) {
                super::super::ButtonState::Pressed
            } else {
                super::super::ButtonState::Released
            },
            key: (index / 2).to_string(),
            physical_key: PhysicalKey::Unidentified(cosmic::iced::keyboard::key::NativeCode::Xkb(
                (index / 2) as u32,
            )),
            location: super::super::BrowserKeyLocation::Standard,
            modifiers: super::super::BrowserModifiers::default(),
            repeat: false,
            composing: false,
        }
    }

    #[test]
    fn typing_burst_preserves_key_edges_and_command_order_with_a_full_command_queue() {
        let handle = BrowserHandle::fixture();
        fill_queue(&handle.mailbox);
        let keys: Vec<_> = (0..COMMAND_CAPACITY * 3).map(key_event).collect();
        let split = KEY_BATCH_SIZE + 2;
        for key in &keys[..split] {
            handle.input(key.clone()).unwrap();
        }
        handle.set_focused(false).unwrap();
        handle.input(BrowserInput::MouseLeave).unwrap();
        for key in &keys[split..] {
            handle.input(key.clone()).unwrap();
        }

        for _ in 0..COMMAND_CAPACITY {
            assert!(!handle.mailbox.receiver().is_empty());
            assert!(matches!(handle.mailbox.try_recv(), Some(Command::Reload)));
        }
        let Some(Command::Keys(first)) = handle.mailbox.try_recv() else {
            panic!("expected the first batch of keys");
        };
        assert_eq!(first, keys[..KEY_BATCH_SIZE]);
        let Some(Command::Keys(second)) = handle.mailbox.try_recv() else {
            panic!("expected the remaining keys before the focus update");
        };
        assert_eq!(second, keys[KEY_BATCH_SIZE..split]);
        assert!(matches!(
            handle.mailbox.try_recv(),
            Some(Command::WakeCoalesced)
        ));
        assert_eq!(handle.mailbox.drain_coalesced().focused, Some(false));
        assert!(matches!(
            handle.mailbox.try_recv(),
            Some(Command::Input(BrowserInput::MouseLeave))
        ));

        let mut tail = Vec::new();
        while !handle.mailbox.receiver().is_empty() {
            let Some(Command::Keys(batch)) = handle.mailbox.try_recv() else {
                panic!("expected a batch of keys after the focus update and mouse event");
            };
            assert!(batch.len() <= KEY_BATCH_SIZE);
            tail.extend(batch);
        }
        assert_eq!(tail, keys[split..]);
    }

    #[test]
    fn excess_input_does_not_use_control_capacity_and_recovers_after_drain() {
        let handle = BrowserHandle::fixture();
        // Starting the last batch would leave no room for its first key's
        // release if another command arrived before it.
        let key_capacity = (INPUT_COMMAND_CAPACITY - 1) * KEY_BATCH_SIZE;
        for index in 0..=key_capacity {
            handle.input(key_event(index)).unwrap();
        }
        handle.back().unwrap();

        let Some(Command::Keys(first)) = handle.mailbox.try_recv() else {
            panic!("expected the first batch of keys");
        };
        let next = key_event(key_capacity + 2);
        handle.input(key_event(key_capacity + 1)).unwrap();
        handle.input(next.clone()).unwrap();
        let next_up = key_event(key_capacity + 3);
        handle.input(next_up.clone()).unwrap();

        let mut accepted = first;
        loop {
            match handle.mailbox.try_recv() {
                Some(Command::Keys(keys)) => accepted.extend(keys),
                Some(Command::Back) => break,
                other => panic!("expected keys or Back, got {other:?}"),
            }
        }
        assert_eq!(
            accepted,
            (0..key_capacity).map(key_event).collect::<Vec<_>>()
        );
        let Some(Command::Keys(keys)) = handle.mailbox.try_recv() else {
            panic!("expected the key queued after Back");
        };
        assert_eq!(keys, [next, next_up]);
        assert!(handle.mailbox.receiver().is_empty());

        handle.mailbox.mark_engine_gone();
        assert_eq!(handle.input(key_event(0)), Err(BrowserError::ThreadStopped));
    }

    fn mouse(button: BrowserMouseButton, state: ButtonState) -> BrowserInput {
        BrowserInput::MouseButton {
            button,
            state,
            point: super::super::DevicePoint { x: 10.0, y: 20.0 },
        }
    }

    fn touch(id: i32, state: TouchState) -> BrowserInput {
        BrowserInput::Touch {
            id,
            state,
            point: super::super::DevicePoint { x: 10.0, y: 20.0 },
        }
    }

    fn dispatched_input(command: Option<Command>) -> Vec<BrowserInput> {
        match command {
            Some(Command::Input(input)) => vec![input],
            Some(Command::Keys(keys)) => keys,
            other => panic!("expected input, got {other:?}"),
        }
    }

    #[test]
    fn saturated_queue_keeps_releases_for_queued_and_dispatched_presses() {
        let handle = BrowserHandle::fixture();
        let dispatched = [
            key_event(0),
            mouse(BrowserMouseButton::Other(7), ButtonState::Pressed),
            touch(1, TouchState::Down),
        ];
        for input in &dispatched {
            handle.input(input.clone()).unwrap();
            assert_eq!(dispatched_input(handle.mailbox.try_recv()), [input.clone()]);
        }
        let queued = [
            key_event(2),
            mouse(BrowserMouseButton::Other(8), ButtonState::Pressed),
            touch(2, TouchState::Down),
        ];
        for input in &queued {
            handle.input(input.clone()).unwrap();
        }

        let filler = INPUT_COMMAND_CAPACITY - dispatched.len() - 2 * queued.len();
        for _ in 0..filler {
            handle.input(BrowserInput::MouseLeave).unwrap();
        }
        handle.back().unwrap();
        handle.input(BrowserInput::MouseLeave).unwrap();

        let mut key_up = key_event(1);
        if let BrowserInput::Key { key, .. } = &mut key_up {
            // Modifiers can change the logical key while it is held.
            *key = "changed".into();
        }
        let releases = [
            key_up,
            mouse(BrowserMouseButton::Other(7), ButtonState::Released),
            touch(1, TouchState::Up),
            key_event(3),
            mouse(BrowserMouseButton::Other(8), ButtonState::Released),
            touch(2, TouchState::Cancel),
        ];
        for input in &releases {
            handle.input(input.clone()).unwrap();
        }

        for input in queued {
            assert_eq!(dispatched_input(handle.mailbox.try_recv()), [input]);
        }
        for _ in 0..filler {
            assert_eq!(
                dispatched_input(handle.mailbox.try_recv()),
                [BrowserInput::MouseLeave]
            );
        }
        assert!(matches!(handle.mailbox.try_recv(), Some(Command::Back)));
        for input in releases {
            assert_eq!(dispatched_input(handle.mailbox.try_recv()), [input]);
        }
        assert!(handle.mailbox.try_recv().is_none());
        assert!(handle.mailbox.receiver().is_empty());
    }

    #[test]
    fn a_rejected_press_cannot_leak_motion_repeat_or_release_after_space_opens() {
        let handle = BrowserHandle::fixture();
        for _ in 0..INPUT_COMMAND_CAPACITY {
            handle.input(BrowserInput::MouseLeave).unwrap();
        }
        let presses = [
            key_event(0),
            mouse(BrowserMouseButton::Left, ButtonState::Pressed),
            touch(1, TouchState::Down),
        ];
        for input in &presses {
            handle.input(input.clone()).unwrap();
        }
        for _ in 0..INPUT_COMMAND_CAPACITY {
            assert_eq!(
                dispatched_input(handle.mailbox.try_recv()),
                [BrowserInput::MouseLeave]
            );
        }

        let mut repeat = key_event(0);
        if let BrowserInput::Key { repeat, .. } = &mut repeat {
            *repeat = true;
        }
        let releases = [
            key_event(1),
            mouse(BrowserMouseButton::Left, ButtonState::Released),
            touch(1, TouchState::Up),
        ];
        handle.input(repeat).unwrap();
        handle.input(touch(1, TouchState::Move)).unwrap();
        for input in &releases {
            handle.input(input.clone()).unwrap();
        }
        assert!(handle.mailbox.try_recv().is_none());

        for (press, release) in presses.into_iter().zip(releases) {
            handle.input(press.clone()).unwrap();
            assert_eq!(dispatched_input(handle.mailbox.try_recv()), [press]);
            handle.input(release.clone()).unwrap();
            assert_eq!(dispatched_input(handle.mailbox.try_recv()), [release]);
        }
        assert!(handle.mailbox.receiver().is_empty());
    }

    #[test]
    fn touch_motion_coalesces_between_its_press_and_cancel() {
        let handle = BrowserHandle::fixture();
        handle.set_focused(true).unwrap();
        let down = touch(1, TouchState::Down);
        let cancel = touch(1, TouchState::Cancel);
        let latest_motion = BrowserInput::Touch {
            id: 1,
            state: TouchState::Move,
            point: super::super::DevicePoint { x: 30.0, y: 40.0 },
        };
        for input in [
            down.clone(),
            touch(1, TouchState::Move),
            latest_motion.clone(),
            cancel.clone(),
        ] {
            handle.input(input).unwrap();
        }

        assert!(matches!(
            handle.mailbox.try_recv(),
            Some(Command::WakeCoalesced)
        ));
        for input in [down, latest_motion, cancel] {
            assert_eq!(dispatched_input(handle.mailbox.try_recv()), [input]);
        }
        assert!(handle.mailbox.try_recv().is_none());
    }

    #[test]
    fn a_key_released_after_refocus_still_reaches_the_browser() {
        let handle = BrowserHandle::fixture();
        let down = key_event(0);
        handle.input(down.clone()).unwrap();
        assert_eq!(dispatched_input(handle.mailbox.try_recv()), [down.clone()]);

        handle.set_focused(false).unwrap();
        assert!(matches!(
            handle.mailbox.try_recv(),
            Some(Command::WakeCoalesced)
        ));
        assert_eq!(handle.mailbox.drain_coalesced().focused, Some(false));
        handle.set_focused(true).unwrap();
        assert!(matches!(
            handle.mailbox.try_recv(),
            Some(Command::WakeCoalesced)
        ));
        assert_eq!(handle.mailbox.drain_coalesced().focused, Some(true));

        let up = key_event(1);
        handle.input(up.clone()).unwrap();
        assert_eq!(dispatched_input(handle.mailbox.try_recv()), [up]);
    }

    #[test]
    fn a_shortcut_release_cannot_complete_an_abandoned_key_press() {
        let handle = BrowserHandle::fixture();
        let down = key_event(0);
        let BrowserInput::Key { physical_key, .. } = down else {
            unreachable!();
        };
        handle.input(down).unwrap();
        dispatched_input(handle.mailbox.try_recv());
        handle.set_focused(false).unwrap();
        engine_drain(&handle.mailbox);

        handle.shortcut_pressed(physical_key);
        handle.input(key_event(1)).unwrap();
        assert!(handle.mailbox.try_recv().is_none());
    }

    #[test]
    fn a_remounted_card_accepts_a_fresh_press_after_losing_capture() {
        let handle = BrowserHandle::fixture();
        let down = mouse(BrowserMouseButton::Left, ButtonState::Pressed);
        handle.input(down.clone()).unwrap();
        assert_eq!(dispatched_input(handle.mailbox.try_recv()), [down.clone()]);
        handle.set_visible(false).unwrap();
        handle.set_visible(true).unwrap();
        assert!(matches!(
            handle.mailbox.try_recv(),
            Some(Command::WakeCoalesced)
        ));

        let up = mouse(BrowserMouseButton::Left, ButtonState::Released);
        handle.input(down.clone()).unwrap();
        handle.input(up.clone()).unwrap();
        assert_eq!(dispatched_input(handle.mailbox.try_recv()), [down]);
        assert_eq!(dispatched_input(handle.mailbox.try_recv()), [up]);
    }

    #[test]
    fn switching_wheel_units_preserves_all_pending_distance_and_latest_hit_point() {
        let handle = BrowserHandle::fixture();
        for (y, unit, x) in [
            (-1.0, super::super::WheelUnit::Lines, 4.0),
            (-12.5, super::super::WheelUnit::Pixels, 8.0),
            (0.5, super::super::WheelUnit::Lines, 10.0),
        ] {
            handle
                .input(BrowserInput::Wheel {
                    x: 0.0,
                    y,
                    unit,
                    point: super::super::DevicePoint { x, y: 20.0 },
                })
                .unwrap();
        }
        assert!(matches!(
            handle.mailbox.try_recv(),
            Some(Command::WakeCoalesced)
        ));
        assert!(handle.mailbox.try_recv().is_none());
        assert_eq!(
            handle.mailbox.drain_coalesced().wheel,
            Some(BrowserInput::Wheel {
                x: 0.0,
                y: -50.5,
                unit: super::super::WheelUnit::Pixels,
                point: super::super::DevicePoint { x: 10.0, y: 20.0 },
            })
        );
    }

    #[test]
    fn wheel_deltas_accumulate_without_unbounding_queue() {
        let mailbox = CommandMailbox::new();
        for _ in 0..40 {
            let input = BrowserInput::Wheel {
                x: 1.0,
                y: -2.0,
                unit: super::super::WheelUnit::Pixels,
                point: super::super::DevicePoint { x: 4.0, y: 8.0 },
            };
            mailbox
                .update_coalesced(|commands| {
                    if let Some(BrowserInput::Wheel { x, y, .. }) = &mut commands.wheel {
                        *x += 1.0;
                        *y -= 2.0;
                    } else {
                        commands.wheel = Some(input);
                    }
                })
                .unwrap();
        }
        assert!(matches!(mailbox.try_recv(), Some(Command::WakeCoalesced)));
        let commands = mailbox.drain_coalesced();
        assert!(matches!(
            commands.wheel,
            Some(BrowserInput::Wheel {
                x: 40.0,
                y: -80.0,
                ..
            })
        ));
    }

    #[test]
    fn shutdown_flag_does_not_depend_on_queue_capacity() {
        let mailbox = CommandMailbox::new();
        for _ in 0..COMMAND_CAPACITY {
            mailbox.send(Command::Reload).unwrap();
        }
        mailbox.request_shutdown();
        assert!(mailbox.shutdown_requested());
    }

    #[test]
    fn shutdown_wakes_an_idle_engine() {
        let mailbox = CommandMailbox::new();
        assert!(mailbox.receiver().is_empty());
        mailbox.request_shutdown();
        assert!(!mailbox.receiver().is_empty());
        assert!(mailbox.try_recv().is_none());
        assert!(mailbox.shutdown_requested());
    }

    #[test]
    fn explicit_shutdown_waits_for_teardown_once_and_is_idempotent() {
        let mailbox = CommandMailbox::new();
        let engine_mailbox = mailbox.clone();
        let (teardown, teardown_done) = crossbeam_channel::bounded::<()>(0);
        let released = Arc::new(AtomicBool::new(false));
        let engine_released = released.clone();
        std::thread::spawn(move || {
            while !engine_mailbox.shutdown_requested() {
                std::thread::yield_now();
            }
            engine_released.store(true, Ordering::Release);
            // Dropping the sender is the card's teardown barrier: the engine
            // does it only after the card's resources are destroyed.
            drop(teardown);
        });
        let mut handle = BrowserHandle {
            mailbox,
            events: EventBus::new(),
            teardown: Some(teardown_done),
        };

        handle.shutdown();
        assert!(released.load(Ordering::Acquire));
        assert!(handle.teardown.is_none());

        handle.shutdown();
        assert!(handle.teardown.is_none());
    }

    #[test]
    fn state_telemetry_is_replaced_in_place() {
        let events = EventBus::new();
        for index in 0..EVENT_CAPACITY {
            assert!(events.semantic(BrowserEvent::TitleChanged(Some(index.to_string()))));
        }
        assert!(events.wake_rx.try_recv().is_ok());
        assert!(events.wake_rx.try_recv().is_err());

        assert_eq!(events.queued_len(), 1);
        assert!(matches!(
            events.try_recv(),
            Ok(BrowserEvent::TitleChanged(Some(title))) if title == (EVENT_CAPACITY - 1).to_string()
        ));
    }

    #[test]
    fn pdf_fetch_progress_coalesces_and_completion_edges_survive_a_full_queue() {
        use super::super::PdfFetchUpdate;
        let events = EventBus::new();
        for sequence in 0..EVENT_CAPACITY {
            events.semantic(BrowserEvent::Delegate(
                super::super::DelegateRequest::ClipboardRead {
                    id: DelegateRequestId(sequence as u64),
                    primary: false,
                },
            ));
        }
        assert!(events.semantic(BrowserEvent::PdfFetch {
            job: 7,
            update: PdfFetchUpdate::Finished {
                path: "/cache/doc.pdf".into(),
                bytes: 42,
            },
        }));
        assert!(events.semantic(BrowserEvent::PdfFetch {
            job: 8,
            update: PdfFetchUpdate::TooLarge,
        }));
        let edges: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                BrowserEvent::PdfFetch { job, update } => Some((job, update)),
                _ => None,
            })
            .collect();
        assert_eq!(
            edges,
            [
                (
                    7,
                    PdfFetchUpdate::Finished {
                        path: "/cache/doc.pdf".into(),
                        bytes: 42,
                    }
                ),
                (8, PdfFetchUpdate::TooLarge),
            ]
        );

        for received in [10, 20, 30] {
            assert!(events.semantic(BrowserEvent::PdfFetch {
                job: 9,
                update: PdfFetchUpdate::Progress {
                    received,
                    total: Some(100),
                },
            }));
        }
        let progress: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| match event {
                BrowserEvent::PdfFetch {
                    update: PdfFetchUpdate::Progress { received, .. },
                    ..
                } => received,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(progress, [30]);
    }

    #[test]
    fn pressure_evicts_only_telemetry_and_preserves_control_edges() {
        let events = EventBus::new();
        for sequence in 0..EVENT_CAPACITY - CRITICAL_EVENT_RESERVE - 2 {
            assert!(events.semantic(BrowserEvent::Delegate(
                super::super::DelegateRequest::ClipboardRead {
                    id: DelegateRequestId(sequence as u64 + 100),
                    primary: false,
                },
            )));
        }
        assert!(events.semantic(BrowserEvent::LoadStateChanged("Loading".into())));
        assert!(events.semantic(BrowserEvent::Delegate(
            super::super::DelegateRequest::ClipboardRead {
                id: DelegateRequestId(7),
                primary: false,
            },
        )));
        assert!(events.semantic(BrowserEvent::Ready {
            backend: super::super::BackendSelection {
                selected: super::super::BrowserBackend::CefHost,
            },
        }));
        assert!(events.semantic(BrowserEvent::Crashed {
            reason: "fatal".into(),
            backtrace: None,
        }));
        assert!(events.semantic(BrowserEvent::ClosedByContent));
        for lifecycle in [
            super::super::BrowserLifecycle::Visible,
            super::super::BrowserLifecycle::OffscreenHot,
            super::super::BrowserLifecycle::Hibernating,
            super::super::BrowserLifecycle::Hibernated,
            super::super::BrowserLifecycle::Closed,
        ] {
            assert!(events.semantic(BrowserEvent::LifecycleChanged(lifecycle)));
        }

        assert_eq!(
            events.queued_len(),
            EVENT_CAPACITY - CRITICAL_EVENT_RESERVE + 4
        );
        let queued = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
        assert!(queued.iter().any(|event| matches!(
            event,
            BrowserEvent::Delegate(super::super::DelegateRequest::ClipboardRead {
                id: DelegateRequestId(7),
                primary: false,
            })
        )));
        assert!(
            queued
                .iter()
                .any(|event| matches!(event, BrowserEvent::Ready { .. }))
        );
        assert!(
            queued
                .iter()
                .any(|event| matches!(event, BrowserEvent::Crashed { .. }))
        );
        assert!(
            queued
                .iter()
                .any(|event| matches!(event, BrowserEvent::ClosedByContent))
        );
        assert!(queued.iter().any(|event| matches!(
            event,
            BrowserEvent::LifecycleChanged(super::super::BrowserLifecycle::Closed)
        )));
        assert_eq!(
            queued
                .iter()
                .filter(|event| matches!(event, BrowserEvent::LifecycleChanged(_)))
                .count(),
            1
        );
    }

    #[test]
    fn a_full_queue_keeps_the_latest_address_and_history() {
        let url = |path: &str| url::Url::parse(&format!("https://example.test/{path}")).unwrap();
        let address = |path: &str| BrowserEvent::UrlChanged(url(path));
        let history = |path: &str| BrowserEvent::HistoryChanged {
            entries: vec![url(path)],
            current: 0,
        };
        let fill = |events: &EventBus| {
            for sequence in 0..EVENT_CAPACITY {
                events.semantic(BrowserEvent::Delegate(
                    super::super::DelegateRequest::ClipboardRead {
                        id: DelegateRequestId(sequence as u64),
                        primary: false,
                    },
                ));
            }
        };
        for address_first in [true, false] {
            let send = |events: &EventBus, path: &str| {
                let mut pair = [address(path), history(path)];
                if !address_first {
                    pair.reverse();
                }
                for event in pair {
                    assert!(events.semantic(event));
                }
            };
            let kept = |events: &EventBus| {
                let (mut addresses, mut histories) = (Vec::new(), Vec::new());
                while let Ok(event) = events.try_recv() {
                    match event {
                        BrowserEvent::UrlChanged(url) => addresses.push(url),
                        BrowserEvent::HistoryChanged { entries, .. } => histories.push(entries),
                        _ => {}
                    }
                }
                (addresses, histories)
            };
            // Sent to a queue already full, and then again.
            let events = EventBus::new();
            fill(&events);
            send(&events, "old");
            send(&events, "new");
            assert_eq!(kept(&events), (vec![url("new")], vec![vec![url("new")]]));

            // Waiting while the queue fills.
            let events = EventBus::new();
            send(&events, "new");
            fill(&events);
            assert_eq!(kept(&events), (vec![url("new")], vec![vec![url("new")]]));
        }
    }

    #[test]
    fn delegate_rejection_keeps_the_queue_bounded() {
        let events = EventBus::new();
        for sequence in 0..EVENT_CAPACITY - CRITICAL_EVENT_RESERVE {
            assert!(events.semantic(BrowserEvent::Delegate(
                super::super::DelegateRequest::ClipboardRead {
                    id: DelegateRequestId(sequence as u64),
                    primary: false,
                },
            )));
        }
        assert!(events.semantic(BrowserEvent::Ready {
            backend: super::super::BackendSelection {
                selected: super::super::BrowserBackend::CefHost,
            },
        }));
        assert!(events.semantic(BrowserEvent::Crashed {
            reason: "fatal".into(),
            backtrace: None,
        }));
        assert!(events.semantic(BrowserEvent::ClosedByContent));
        assert!(events.semantic(BrowserEvent::LifecycleChanged(
            super::super::BrowserLifecycle::Closed,
        )));

        assert!(!events.semantic(BrowserEvent::Delegate(
            super::super::DelegateRequest::ClipboardRead {
                id: DelegateRequestId(EVENT_CAPACITY as u64),
                primary: false,
            },
        )));
        assert_eq!(
            events.queued_len(),
            EVENT_CAPACITY - CRITICAL_EVENT_RESERVE + 4
        );
    }
}
