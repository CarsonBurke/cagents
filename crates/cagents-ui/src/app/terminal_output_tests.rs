//! Real hosted-client delivery into Application::update; no daemon or PTY.
use super::worktree_ui::card_directory;
use super::*;
use crate::terminal::{
    RenderSnapshot,
    ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, FrameError, MAX_FRAME_BYTES, PROTOCOL_VERSION,
        ProtocolError, ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse,
        TerminalDescriptor, TerminalSnapshot, WireTerminalEvent, write_frame,
    },
};
use std::{
    cell::Cell,
    os::unix::net::UnixListener,
    sync::atomic::{AtomicBool, Ordering},
    thread,
};

thread_local! {
    static PROJECTIONS: Cell<usize> = const { Cell::new(0) };
    static PROTECTIONS: Cell<usize> = const { Cell::new(0) };
    static OWNER_RESOLUTIONS: Cell<usize> = const { Cell::new(0) };
    static FOLDER_ROOT_REFRESHES: Cell<usize> = const { Cell::new(0) };
    static CHROME_SYNCS: Cell<usize> = const { Cell::new(0) };
    static CARD_INDEXES: Cell<usize> = const { Cell::new(0) };
    static CARD_LOOKUP_SCANS: Cell<usize> = const { Cell::new(0) };
    static PERSISTS: Cell<usize> = const { Cell::new(0) };
    static SOURCE_CONTROL_REBINDS: Cell<usize> = const { Cell::new(0) };
    static SETTINGS_CAPTURES: Cell<usize> = const { Cell::new(0) };
    static CAPTURED_SIDEBAR: std::cell::RefCell<Option<crate::sidebar::SidebarView>> =
        const { std::cell::RefCell::new(None) };
    static SIDEBAR_REFRESHES: Cell<usize> = const { Cell::new(0) };
    static INCREMENTAL_SIDEBAR_REFRESHES: Cell<usize> = const { Cell::new(0) };
}
pub(super) fn record_projection() {
    if super::projection_oracle::verifying() {
        return;
    }
    PROJECTIONS.set(PROJECTIONS.get() + 1);
}
pub(super) fn record_protection() {
    if super::projection_oracle::verifying() {
        return;
    }
    PROTECTIONS.set(PROTECTIONS.get() + 1);
}
pub(super) fn record_owner_resolution() {
    if super::projection_oracle::verifying() {
        return;
    }
    OWNER_RESOLUTIONS.set(OWNER_RESOLUTIONS.get() + 1);
}
pub(super) fn record_folder_root_refresh() {
    if super::projection_oracle::verifying() {
        return;
    }
    FOLDER_ROOT_REFRESHES.set(FOLDER_ROOT_REFRESHES.get() + 1);
}
pub(super) fn record_chrome() {
    if super::projection_oracle::verifying() {
        return;
    }
    CHROME_SYNCS.set(CHROME_SYNCS.get() + 1);
}
pub(super) fn record_card_index() {
    if super::projection_oracle::verifying() {
        return;
    }
    CARD_INDEXES.set(CARD_INDEXES.get() + 1);
}
pub(super) fn record_card_lookup_scan() {
    if super::projection_oracle::verifying() {
        return;
    }
    CARD_LOOKUP_SCANS.set(CARD_LOOKUP_SCANS.get() + 1);
}
pub(super) fn record_persist() {
    if super::projection_oracle::verifying() {
        return;
    }
    PERSISTS.set(PERSISTS.get() + 1);
}
pub(super) fn record_source_control_rebind() {
    if super::projection_oracle::verifying() {
        return;
    }
    SOURCE_CONTROL_REBINDS.set(SOURCE_CONTROL_REBINDS.get() + 1);
}
pub(super) fn record_settings_capture() {
    if super::projection_oracle::verifying() {
        return;
    }
    SETTINGS_CAPTURES.set(SETTINGS_CAPTURES.get() + 1);
}
pub(super) fn record_captured_view(sidebar: &crate::sidebar::SidebarView) {
    if super::projection_oracle::verifying() {
        return;
    }
    CAPTURED_SIDEBAR.set(Some(sidebar.clone()));
}
/// The sidebar view the last settings save this thread could write held.
pub(super) fn captured_sidebar_view() -> Option<crate::sidebar::SidebarView> {
    CAPTURED_SIDEBAR.take()
}
/// How many times this thread has rebound source control to the focus.
pub(super) fn source_control_rebinds() -> usize {
    SOURCE_CONTROL_REBINDS.get()
}
/// How many settings saves this thread has captured, whether or not the
/// window could write them.
pub(super) fn settings_captures() -> usize {
    SETTINGS_CAPTURES.get()
}
pub(super) fn record_sidebar_refresh() {
    if super::projection_oracle::verifying() {
        return;
    }
    SIDEBAR_REFRESHES.set(SIDEBAR_REFRESHES.get() + 1);
}
pub(super) fn record_incremental_sidebar_refresh() {
    if super::projection_oracle::verifying() {
        return;
    }
    INCREMENTAL_SIDEBAR_REFRESHES.set(INCREMENTAL_SIDEBAR_REFRESHES.get() + 1);
}
/// How many times this thread has rebuilt the sidebar's channel rows.
pub(super) fn sidebar_refreshes() -> usize {
    SIDEBAR_REFRESHES.get()
}
/// How many times this thread took the incremental single-card sidebar status
/// fast path.
pub(super) fn incremental_sidebar_refreshes() -> usize {
    INCREMENTAL_SIDEBAR_REFRESHES.get()
}
/// How many times this thread has handed the workspace to the writer.
pub(super) fn persists() -> usize {
    PERSISTS.get()
}
/// How many updates on this thread have rebuilt the whole projection.
pub(super) fn projections() -> usize {
    PROJECTIONS.get()
}
/// How many times this thread has refreshed the panes' chrome.
pub(super) fn chrome_syncs() -> usize {
    CHROME_SYNCS.get()
}
fn counts() -> (usize, usize) {
    (PROJECTIONS.get(), PROTECTIONS.get())
}
fn reset() {
    PROJECTIONS.set(0);
    PROTECTIONS.set(0);
    OWNER_RESOLUTIONS.set(0);
    CHROME_SYNCS.set(0);
    CARD_INDEXES.set(0);
    CARD_LOOKUP_SCANS.set(0);
    PERSISTS.set(0);
    SIDEBAR_REFRESHES.set(0);
}

#[derive(Debug)]
enum ObservedInput {
    Connect,
    Paste(String),
    Input(Vec<u8>),
    Key(crate::terminal::KeyInput),
    Copy(uuid::Uuid),
}

pub(super) struct Peer {
    _directory: tempfile::TempDir,
    pub(super) handle: HostedTerminalHandle,
    send: crossbeam_channel::Sender<ServerMessage>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    sequence: u64,
    reject_next_paste: Arc<AtomicBool>,
    reject_next_key: Arc<std::sync::Mutex<Option<ProtocolError>>>,
    reject_next_copy: Arc<AtomicBool>,
    reject_next_search: Arc<AtomicBool>,
    lost: Arc<AtomicBool>,
    observed: crossbeam_channel::Receiver<ObservedInput>,
}
impl Peer {
    pub(super) fn new(session: TerminalSession, proof: HostSessionProof) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("output.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let id = session.id;
        let mut descriptor = TerminalDescriptor::relaunchable(id, session.launch.clone(), None);
        descriptor.session = session;
        descriptor.attached = true;
        let (send, messages) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let expected_proof = proof.clone();
        let reject_next_paste = Arc::new(AtomicBool::new(false));
        let reject_paste = Arc::clone(&reject_next_paste);
        let reject_next_key = Arc::new(std::sync::Mutex::new(None));
        let reject_key = Arc::clone(&reject_next_key);
        let reject_next_copy = Arc::new(AtomicBool::new(false));
        let reject_copy = Arc::clone(&reject_next_copy);
        let reject_next_search = Arc::new(AtomicBool::new(false));
        let reject_search = Arc::clone(&reject_next_search);
        let lost = Arc::new(AtomicBool::new(false));
        let loses = Arc::clone(&lost);
        let (observe, observed) = crossbeam_channel::unbounded();
        let worker = thread::spawn(move || {
            let accept = || {
                let deadline = Instant::now() + Duration::from_secs(3);
                let stream = loop {
                    if stopping.load(Ordering::Relaxed) {
                        return None;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(error) => panic!("private accept: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_millis(10)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                Some(stream)
            };
            let Some(mut stream) = accept() else {
                return;
            };
            let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
            let mut connected = false;
            let mut replaced = false;
            while !stopping.load(Ordering::Relaxed) {
                if loses.swap(false, Ordering::Relaxed) {
                    drop(stream);
                    let Some(next) = accept() else {
                        return;
                    };
                    stream = next;
                    codec = FrameCodec::new(MAX_FRAME_BYTES);
                    connected = false;
                    replaced = true;
                }
                for message in messages.try_iter() {
                    if write_frame(
                        &mut stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: None,
                            proof: proof.clone(),
                            message,
                        },
                    )
                    .is_err()
                    {
                        return;
                    }
                }
                let request: ClientEnvelope = match codec.read(&mut stream) {
                    Ok(Some(request)) => request,
                    Ok(None) => return,
                    Err(FrameError::Io(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => panic!("private decode: {error}"),
                };
                // Observe only fixture input/connection kinds, never copy an
                // Authenticate request or its inherited opaque authority.
                let observed_request = match &request.request {
                    ClientRequest::Connect { .. } => Some(ObservedInput::Connect),
                    ClientRequest::Paste { text, .. } => Some(ObservedInput::Paste(text.clone())),
                    ClientRequest::Input { bytes, .. } => Some(ObservedInput::Input(bytes.clone())),
                    ClientRequest::Key { input, .. } => Some(ObservedInput::Key(input.clone())),
                    ClientRequest::CopyTerminalSelection { request, .. } => {
                        Some(ObservedInput::Copy(*request))
                    }
                    _ => None,
                };
                let message = if !connected {
                    assert!(matches!(request.request, ClientRequest::Connect { .. }));
                    connected = true;
                    if replaced {
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::ProofMismatch,
                            "another daemon",
                            false,
                        ))
                    } else {
                        ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof: proof.clone(),
                                resumed: vec![descriptor.clone()],
                            },
                        }
                    }
                } else if matches!(request.request, ClientRequest::Paste { .. })
                    && reject_paste.swap(false, Ordering::Relaxed)
                {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::QueueFull,
                        "the terminal command queue is full",
                        true,
                    ))
                } else if matches!(request.request, ClientRequest::Key { .. })
                    && let Some(error) = reject_key.lock().unwrap().take()
                {
                    ServerMessage::Error(error)
                } else if matches!(request.request, ClientRequest::CopyTerminalSelection { .. })
                    && reject_copy.swap(false, Ordering::Relaxed)
                {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "fixture copy refused",
                        false,
                    ))
                } else if matches!(request.request, ClientRequest::SearchTerminal { .. })
                    && reject_search.swap(false, Ordering::Relaxed)
                {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "fixture search refused",
                        false,
                    ))
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    }
                };
                if write_frame(
                    &mut stream,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof.clone(),
                        message,
                    },
                )
                .is_err()
                {
                    return;
                }
                if let Some(request) = observed_request {
                    observe.send(request).unwrap();
                }
            }
        });
        let handle =
            HostedTerminalHandle::connect_at(socket, id, Some(expected_proof), |_| {}).unwrap();
        let peer = Self {
            _directory: directory,
            handle,
            send,
            stop,
            worker: Some(worker),
            sequence: 0,
            reject_next_paste,
            reject_next_key,
            reject_next_copy,
            reject_next_search,
            lost,
            observed,
        };
        peer.handle
            .wait_until_attached(Duration::from_secs(3))
            .unwrap();
        peer
    }
    /// The connection drops, and the daemon that answers next is another, so
    /// the handle gives up. `app` hears of it.
    fn lose(&mut self, app: &mut Cagents, card: CardId) {
        self.lost.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.handle.events().is_empty() {
            assert!(Instant::now() < deadline, "the handle gives up");
            thread::sleep(Duration::from_millis(1));
        }
        drop(app.update(Message::TerminalWake {
            card,
            generation: self.handle.generation(),
        }));
    }
    fn publish(&mut self, event: Option<WireTerminalEvent>) -> u64 {
        self.sequence += 1;
        let id = self.handle.terminal_id();
        if let Some(event) = event {
            self.send
                .send(ServerMessage::Event {
                    terminal_id: id,
                    sequence: self.sequence,
                    event,
                })
                .unwrap();
        }
        let mut snapshot = RenderSnapshot::empty();
        snapshot.generation = self.sequence;
        snapshot.activity = Some(crate::model::TerminalOutputActivity {
            sequence: self.sequence,
            last_output_at_unix_ms: 0,
        });
        self.send
            .send(ServerMessage::Snapshot {
                terminal_id: id,
                snapshot: TerminalSnapshot::full(&snapshot),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.handle.generation() < self.sequence {
            assert!(Instant::now() < deadline, "actual hosted delivery");
            thread::sleep(Duration::from_millis(1));
        }
        self.sequence
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

pub(super) fn fixture() -> (Cagents, CardId, Peer) {
    let mut app = super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let CardKind::Terminal(mut session) = app.card_state(card).unwrap().kind.clone() else {
        panic!()
    };
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("output-test"),
        boot_id: crate::model::BootId::new("output-test"),
        host_incarnation: crate::model::HostIncarnation::new("output-test"),
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    app.card_state_mut(card).unwrap().kind = CardKind::Terminal(session.clone());
    let peer = Peer::new(session, proof);
    app.cards
        .insert(card, CardRuntime::Terminal(peer.handle.clone().into()));
    drop(app.update(Message::TerminalWake {
        card,
        generation: 0,
    }));
    reset();
    (app, card, peer)
}
fn apply(app: &mut Cagents, card: CardId, peer: &mut Peer, event: Option<WireTerminalEvent>) {
    let generation = peer.publish(event);
    drop(app.update(Message::TerminalWake { card, generation }));
}

#[test]
fn grid_output_keeps_workspace_and_protection_preparation_idle() {
    let (mut app, card, mut peer) = fixture();
    let template = app.card_state(card).unwrap().clone();
    for index in 0..200 {
        let mut cold = template.clone();
        cold.id = CardId::new();
        Arc::make_mut(&mut app.durable).cards.push(cold);
        app.known_worktree_roots
            .insert(PathBuf::from(format!("/output-fixture/root-{index}")));
    }
    let durable = Arc::clone(&app.durable);
    app.status = Some(TransientNotice::warning(
        Raised::Background,
        "output test notice",
    ));
    for _ in 0..32 {
        apply(&mut app, card, &mut peer, None);
    }
    assert_eq!(counts(), (0, 0));
    assert!(Arc::ptr_eq(&durable, &app.durable));
    assert_eq!(peer.handle.snapshot().generation, 32);
    assert!(
        app.notices
            .entries
            .iter()
            .any(|notice| notice.notice.message == "output test notice")
    );
}

#[test]
fn semantic_terminal_changes_invalidate_but_identical_reports_do_not() {
    let (mut app, card, mut peer) = fixture();
    let events = [
        WireTerminalEvent::WorkingDirectoryChanged {
            path: "/output-fixture/new".into(),
        },
        WireTerminalEvent::ResumeHintChanged {
            hint: Some("resume-output".into()),
        },
        WireTerminalEvent::AgentActivityChanged {
            activity: Some(crate::agent::Activity::new(
                crate::agent::Provider::Claude,
                crate::agent::ActivityState::Working,
            )),
        },
    ];
    for event in events {
        reset();
        apply(&mut app, card, &mut peer, Some(event.clone()));
        assert_eq!(counts(), (1, 1), "{event:?}");
        reset();
        let durable = Arc::clone(&app.durable);
        apply(&mut app, card, &mut peer, Some(event));
        assert_eq!(counts(), (0, 0));
        assert!(Arc::ptr_eq(&durable, &app.durable));
    }
    reset();
    apply(&mut app, card, &mut peer, Some(WireTerminalEvent::Bell));
    assert_eq!(counts(), (1, 1));
    reset();
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::Completed {
            exit_code: 0,
            signal: None,
            intentional: false,
        }),
    );
    assert_eq!(counts(), (1, 1));
    assert!(app.ended_terminal(card).is_some());
}

fn title(text: &str) -> Option<WireTerminalEvent> {
    Some(WireTerminalEvent::TitleChanged { title: text.into() })
}

/// An animated OSC title (a spinner, a step counter) changes the durable card
/// on every frame. Each one reaches the tab and the window title at once, but
/// it rebuilds no sidebar or protection state and the burst is saved once.
#[test]
fn reported_title_churn_updates_chrome_and_saves_once_per_window() {
    let (mut app, card, mut peer) = fixture();
    let window = app.core.window.header_title.clone();
    for step in 0..20 {
        let text = format!("build step {step}");
        apply(&mut app, card, &mut peer, title(&text));
        assert_eq!(app.card_state(card).unwrap().title, text);
        assert!(app.card_chrome[&card].title.starts_with(&text));
        assert_eq!(
            app.workspace.card(card).unwrap().accessible_name,
            text,
            "the pane's accessible name follows the report"
        );
    }
    assert_ne!(app.core.window.header_title, window);
    assert!(app.core.window.header_title.starts_with("build step 19"));
    assert_eq!(
        counts(),
        (0, 0),
        "a title needs no sidebar or protection pass"
    );
    assert_eq!(CHROME_SYNCS.get(), 20);
    assert_eq!(PERSISTS.get(), 0, "the burst is saved after it, once");
    assert!(!app.reported_title_save.cards.is_empty() && app.reported_title_save.scheduled);

    // An identical report changes nothing at all.
    reset();
    apply(&mut app, card, &mut peer, title("build step 19"));
    assert_eq!((counts(), CHROME_SYNCS.get()), ((0, 0), 0));

    drop(app.update(Message::ReportedTitleSaveDue));
    assert_eq!(PERSISTS.get(), 1);
    assert!(app.reported_title_save.cards.is_empty() && !app.reported_title_save.scheduled);
    drop(app.update(Message::ReportedTitleSaveDue));
    assert_eq!(PERSISTS.get(), 1, "a stale timer has nothing left to save");

    // Another save during a burst carries the title; the burst still arms
    // only its one timer, which saves only what changed after that save.
    reset();
    apply(&mut app, card, &mut peer, title("build step 20"));
    assert!(app.reported_title_save.scheduled);
    app.persist();
    assert!(app.reported_title_save.cards.is_empty());
    drop(app.update(Message::ReportedTitleSaveDue));
    assert_eq!(PERSISTS.get(), 1, "the earlier save already carried it");
    apply(&mut app, card, &mut peer, title("build step 21"));
    apply(&mut app, card, &mut peer, title("build step 22"));
    assert!(!app.reported_title_save.cards.is_empty() && app.reported_title_save.scheduled);
    drop(app.update(Message::ReportedTitleSaveDue));
    assert_eq!(PERSISTS.get(), 2);

    // The timer itself leaves `update`: the first title of a burst returns
    // one more task than the next.
    let mut wake = |text: &str| {
        let generation = peer.publish(title(text));
        app.update(Message::TerminalWake { card, generation })
            .units()
    };
    let (arming, armed) = (wake("build step 23"), wake("build step 24"));
    assert_eq!(arming, armed + 1);
}

/// A title arriving with any other change takes the full projection, and a
/// change that is saved at once saves the title with it.
#[test]
fn a_title_with_a_semantic_change_still_projects_and_saves_everything() {
    let (mut app, card, mut peer) = fixture();
    peer.publish(title("waiting for input"));
    apply(&mut app, card, &mut peer, Some(WireTerminalEvent::Bell));
    assert_eq!(counts(), (1, 1));
    assert_eq!(app.card_state(card).unwrap().title, "waiting for input");
    assert!(
        app.card_chrome[&card]
            .title
            .starts_with("waiting for input")
    );
    assert_eq!(PERSISTS.get(), 0, "a bell is not durable; the title waits");
    assert!(!app.reported_title_save.cards.is_empty());

    reset();
    peer.publish(title("finished"));
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::Completed {
            exit_code: 1,
            signal: None,
            intentional: false,
        }),
    );
    assert_eq!(counts(), (1, 1));
    assert_eq!(PERSISTS.get(), 1, "the completion is saved with the title");
    assert!(app.reported_title_save.cards.is_empty());
    assert_eq!(app.card_state(card).unwrap().title, "finished");
    assert!(app.ended_terminal(card).is_some());
}

/// Messages that only have the window drawn again, for elapsed time, progress
/// or what a transcript's view found out, change nothing the workspace
/// projection reads.
#[test]
fn repaint_ticks_skip_the_projection_tail() {
    use super::chat_ui::{Action, Target};
    let (mut app, card, _peer) = fixture();
    let durable = Arc::clone(&app.durable);
    let target = Target {
        card,
        generation: 0,
    };
    for _ in 0..8 {
        drop(app.update(Message::ChatUi(Action::Tick)));
        drop(app.update(Message::ChatUi(Action::EditsKnown(target))));
        drop(app.update(Message::ChatUi(Action::TaskStopsKnown(target))));
    }
    assert_eq!((counts(), CHROME_SYNCS.get()), ((0, 0), 0));
    assert!(Arc::ptr_eq(&durable, &app.durable));
    // So does a navigation save timer whose burst another save carried.
    assert!(app.navigation_save.is_none());
    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
    assert_eq!(
        (counts(), CHROME_SYNCS.get(), PERSISTS.get()),
        ((0, 0), 0, 0)
    );
    // Any other message still projects.
    drop(app.update(Message::ReportedTitleSaveDue));
    assert_eq!((counts(), CHROME_SYNCS.get()), ((1, 1), 1));
}

/// Background polls keep to their own state, so neither the poll nor its
/// answer rebuilds the projection: each did, at several milliseconds of the
/// UI thread, a few times a second while agents worked.
#[test]
fn background_polls_skip_the_projection_tail() {
    use super::{account_ui, automation_approval, notification_ui, pull_request_ui, refresh_ui};
    let (mut app, _card, _peer) = fixture();
    reset();
    let durable = Arc::clone(&app.durable);
    let worktree = ActiveWorktreeKey {
        project_id: ProjectId::new(),
        worktree_id: crate::model::WorktreeId::new(),
        canonical_path: "/repo/main".into(),
    };
    for _ in 0..4 {
        drop(app.update(Message::PullRequestUi(pull_request_ui::Action::SaveMemory)));
        drop(app.update(Message::Sidebar(SidebarAction::StashesRead {
            key: worktree.clone(),
            stashes: None,
        })));
        drop(app.update(Message::KeptDiscardsRead {
            key: worktree.clone(),
            result: Ok(Default::default()),
        }));
        drop(
            app.update(Message::NotificationUi(notification_ui::Action::Attended(
                None,
            ))),
        );
        drop(app.update(Message::NotificationUi(notification_ui::Action::Used)));
        drop(app.update(Message::AutomationApproval(
            automation_approval::Action::Tick,
        )));
        drop(app.update(Message::AutomationApproval(
            automation_approval::Action::Read {
                generation: 0,
                result: Arc::new(Ok(Default::default())),
            },
        )));
        drop(app.update(Message::AccountUi(account_ui::Action::Tick)));
        drop(app.update(Message::AccountUi(account_ui::Action::OmpRead(
            crate::account::omp::History::Missing,
        ))));
        drop(
            app.update(Message::RefreshUi(refresh_ui::Action::RootChecked {
                project: crate::model::ProjectId::new(),
                present: false,
            })),
        );
    }
    assert_eq!((counts(), CHROME_SYNCS.get()), ((0, 0), 0));
    assert!(Arc::ptr_eq(&durable, &app.durable));
    // Any other message still projects.
    drop(app.update(Message::ReportedTitleSaveDue));
    assert_eq!((counts(), CHROME_SYNCS.get()), ((1, 1), 1));
}

#[test]
fn metadata_edits_keep_saved_card_lookups_current() {
    let (mut app, card, _peer) = fixture();
    let mut history = app.card_state(card).unwrap().clone();
    history.id = CardId::new();
    let closed = history.id;
    history.existence = project_ui::removed_existence("closed");
    let CardKind::Terminal(terminal) = &history.kind else {
        panic!("the fixture card is a terminal");
    };
    let terminal = terminal.id;
    Arc::make_mut(&mut app.durable).cards.push(history);
    drop(app.sync_chrome());
    reset();

    let saved = app.durable.clone();
    let durable = Arc::make_mut(&mut app.durable);
    durable.focused = durable.focused.is_none().then_some(card);
    durable.card_scopes.insert(card, PathBuf::from("/moved"));
    assert!(!Arc::ptr_eq(&app.durable, &saved));
    let state = app.card_state_mut(card).unwrap();
    state.title = "Renamed shell".into();
    let CardKind::Terminal(session) = &mut state.kind else {
        panic!("the fixture card is a terminal");
    };
    session.resume_hint = Some("A newly observed resume hint".into());
    assert_ne!(app.durable.cards.revision(), saved.cards.revision());
    assert!(app.card_indices.is_current(&app.durable.cards));
    assert!(app.closed_terminal_elsewhere(card, terminal));
    assert!(!app.closed_terminal_elsewhere(closed, terminal));
    assert!(!app.closed_terminal_elsewhere(card, TerminalId::new()));
    assert_eq!(app.card_index(CardId::new()), None);
    assert_eq!(CARD_LOOKUP_SCANS.get(), 0);

    drop(app.sync_chrome());
    app.durable = Arc::new((*app.durable).clone());
    drop(app.sync_chrome());
    assert_eq!(CHROME_SYNCS.get(), 2);
    assert_eq!(CARD_INDEXES.get(), 0, "both workspaces share their cards");
}

#[test]
fn stale_card_positions_follow_insertions_moves_and_removals() {
    let (mut app, card, _peer) = fixture();
    app.index_cards();
    reset();
    let mut first = app.card_state(card).unwrap().clone();
    first.id = CardId::new();
    let inserted = first.id;
    Arc::make_mut(&mut app.durable).cards.insert(0, first);
    assert_eq!(app.card_index(inserted), Some(0));
    assert_eq!(app.card_index(card), Some(1));
    assert!(CARD_LOOKUP_SCANS.get() > 0, "a miss in a stale index scans");
    app.index_cards();
    assert_eq!(CARD_INDEXES.get(), 1);

    Arc::make_mut(&mut app.durable).cards.swap(0, 1);
    assert_eq!(app.card_index(card), Some(0));
    assert_eq!(app.card_index(inserted), Some(1));
    app.index_cards();
    assert_eq!(CARD_INDEXES.get(), 2);

    Arc::make_mut(&mut app.durable).cards.remove(1);
    assert_eq!(app.card_index(inserted), None);
    app.index_cards();
    assert_eq!(CARD_INDEXES.get(), 3);
    assert_eq!(app.card_index(card), Some(0));
    assert_eq!(app.card_index(inserted), None);
}

#[test]
fn closed_terminal_lookup_reflects_card_and_session_changes_before_rebuild() {
    let (mut app, card, _peer) = fixture();
    let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
        panic!("the fixture card is a terminal");
    };
    let terminal = session.id;
    let other = CardId::new();
    assert!(
        !app.closed_terminal_elsewhere(other, terminal),
        "an open card is no closed source"
    );
    let index = app.card_index(card).unwrap();
    Arc::make_mut(&mut app.durable).cards[index].existence =
        project_ui::removed_existence("closed");
    let found = |app: &Cagents| {
        assert!(app.closed_terminal_elsewhere(other, terminal));
        assert!(
            !app.closed_terminal_elsewhere(card, terminal),
            "a card is not its own closed source"
        );
    };
    assert!(!app.card_indices.is_current(&app.durable.cards));
    reset();
    found(&app);
    assert!(CARD_LOOKUP_SCANS.get() > 0, "a stale closed lookup scans");
    app.index_cards();
    assert!(app.card_indices.is_current(&app.durable.cards));
    found(&app);

    let replacement = TerminalId::new();
    let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("the fixture card is a terminal");
    };
    session.id = replacement;
    assert!(!app.closed_terminal_elsewhere(other, terminal));
    assert!(app.closed_terminal_elsewhere(other, replacement));
    app.index_cards();
    assert!(!app.closed_terminal_elsewhere(other, terminal));
    assert!(app.closed_terminal_elsewhere(other, replacement));

    let mut second = app.card_state(card).unwrap().clone();
    second.id = other;
    Arc::make_mut(&mut app.durable).cards.push(second);
    app.index_cards();
    assert!(app.closed_terminal_elsewhere(card, replacement));
    assert!(app.closed_terminal_elsewhere(other, replacement));
}

fn copy_range() -> crate::terminal::SearchMatch {
    crate::terminal::SearchMatch {
        start_row: 0,
        start_column: 0,
        end_row: 0,
        end_column: 1,
    }
}

fn click_copy_menu(app: &mut Cagents, card: CardId) {
    use iced::runtime::{UserInterface, user_interface::Cache};
    use iced::{Event, Point, Size, mouse};

    drop(
        app.update(Message::TerminalFind(terminal_ui::Action::Context(
            card,
            Point::ORIGIN,
            Some(copy_range()),
            None,
        ))),
    );
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut ui = UserInterface::build(
        crate::ui_controls::menu_rows(app.terminal_menu(card).unwrap()),
        Size::new(500.0, 500.0),
        Cache::new(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    ui.update(
        &[
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(Point::new(20.0, 18.0)),
        &mut renderer,
        &mut iced::advanced::clipboard::Null,
        &mut messages,
    );
    drop(ui);
    let [copy] = messages.try_into().expect("one action from the Copy row");
    drop(app.update(copy));
}

fn receive_copy_request(peer: &Peer) -> uuid::Uuid {
    for _ in 0..2 {
        match peer.observed.recv_timeout(Duration::from_secs(3)).unwrap() {
            ObservedInput::Copy(request) => return request,
            ObservedInput::Connect => {}
            other => panic!("expected Copy request, received {other:?}"),
        }
    }
    panic!("missing Copy request")
}

fn reply_to_copy(
    app: &mut Cagents,
    card: CardId,
    peer: &mut Peer,
    request: uuid::Uuid,
) -> Task<Message> {
    let generation = peer.publish(Some(WireTerminalEvent::ClipboardText {
        request,
        text: "terminal output".into(),
    }));
    app.update(Message::TerminalWake { card, generation })
}

fn clipboard_effects(task: Task<Message>) -> Vec<iced::runtime::clipboard::Action> {
    use cosmic::iced::futures::StreamExt;
    let Some(effects) = iced::runtime::task::into_stream(task) else {
        return Vec::new();
    };
    cosmic::iced::futures::executor::block_on(
        effects
            .filter_map(|effect| {
                std::future::ready(match effect {
                    iced::runtime::Action::Clipboard(action) => Some(action),
                    _ => None,
                })
            })
            .collect(),
    )
}

fn apply_clipboard_effects(effects: Vec<iced::runtime::clipboard::Action>) -> Vec<String> {
    use iced::runtime::clipboard::Action;
    effects
        .into_iter()
        .filter_map(|effect| match effect {
            Action::Write { contents, .. } => Some(contents),
            Action::WriteIf {
                contents,
                is_current,
                ..
            } => is_current().then_some(contents),
            _ => None,
        })
        .collect()
}

pub(super) fn clipboard_writes(task: Task<Message>) -> Vec<String> {
    apply_clipboard_effects(clipboard_effects(task))
}

#[test]
fn terminal_menu_copy_cannot_overwrite_a_newer_pane_copy() {
    use cagents_ui_transcript::chat_ui::text_copy::{Intent, isolated_context};
    let _context = isolated_context();
    for reply_before_newer_copy in [false, true] {
        let (mut app, card, mut peer) = fixture();
        let older = Intent::begin();
        click_copy_menu(&mut app, card);
        assert!(
            !older.is_current(),
            "the menu copy entered clipboard order before its reply"
        );
        let request = receive_copy_request(&peer);
        reset();
        let waiting_write = reply_before_newer_copy
            .then(|| clipboard_effects(reply_to_copy(&mut app, card, &mut peer, request)));
        let newer = app.update(Message::ChatUi(chat_ui::Action::CopyLiteral(
            "from another pane".into(),
        )));
        assert_eq!(clipboard_writes(newer), ["from another pane"]);

        let reply = waiting_write.unwrap_or_else(|| {
            clipboard_effects(reply_to_copy(&mut app, card, &mut peer, request))
        });
        assert!(apply_clipboard_effects(reply).is_empty());
        assert!(app.terminal_ui.find[&card].pending_copy.is_none());
    }
}

/// A selection that reaches past the rows in view is read from the terminal,
/// for the primary selection alone.
#[test]
fn a_long_selection_reaches_the_primary_selection_and_not_the_clipboard() {
    use cagents_ui_transcript::chat_ui::text_copy::{Intent, isolated_context};
    use iced::advanced::clipboard::Kind;
    use iced::runtime::clipboard::Action;
    let _context = isolated_context();
    let (mut app, card, mut peer) = fixture();
    let copied = Intent::begin();
    drop(
        app.update(Message::TerminalFind(terminal_ui::Action::Selected(
            card,
            Some(copy_range()),
        ))),
    );
    assert!(copied.is_current(), "a copy under way is still the latest");
    let request = receive_copy_request(&peer);
    let effects = clipboard_effects(reply_to_copy(&mut app, card, &mut peer, request));
    let [Action::Write { target, contents }] = effects.as_slice() else {
        panic!("one write to the primary selection");
    };
    assert_eq!(*target, Kind::Primary);
    assert_eq!(contents, "terminal output");

    // One that another selection replaced meanwhile comes too late.
    let select = |app: &mut Cagents, range| {
        drop(
            app.update(Message::TerminalFind(terminal_ui::Action::Selected(
                card, range,
            ))),
        );
    };
    select(&mut app, Some(copy_range()));
    let request = receive_copy_request(&peer);
    select(&mut app, None);
    assert!(clipboard_effects(reply_to_copy(&mut app, card, &mut peer, request)).is_empty());
}

#[test]
fn a_program_copies_only_from_the_focused_terminal_of_the_window_in_use() {
    use crate::terminal::ProgramClipboard::Standard;
    use cagents_ui_transcript::chat_ui::text_copy::isolated_context;
    let _context = isolated_context();
    let (mut app, card, _peer) = fixture();
    let copy = |app: &Cagents, card| {
        clipboard_writes(app.write_program_clipboard(card, Standard, "yanked".into()))
    };
    app.refresh_ui.focused = true;
    app.set_exposure(card, Exposure::Visible);
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(copy(&app, card), ["yanked"]);
    assert!(copy(&app, CardId::new()).is_empty());
    app.refresh_ui.focused = false;
    assert!(copy(&app, card).is_empty());
    app.refresh_ui.focused = true;
    app.set_exposure(card, Exposure::Offscreen);
    assert!(copy(&app, card).is_empty());
    app.set_exposure(card, Exposure::Visible);
    app.settings.terminal_clipboard_write = false;
    assert!(copy(&app, card).is_empty());
}

#[test]
fn a_docked_files_filter_takes_keys_from_the_live_terminal_until_focus_returns() {
    use super::{
        pane_inspector::tests::{pane_input, pane_keyboard},
        tests::KeyPress,
    };
    use iced::{Event, Size, runtime::user_interface::Cache};

    let (mut app, card, peer) = fixture();
    let size = Size::new(1200.0, 800.0);
    app.refresh_ui.focused = true;
    drop(app.update(Message::Viewport {
        generation: app.workspace_view_generation,
        event: WorkspaceViewportEvent::Resized(size.width),
    }));
    app.open_pane_inspector_now(card);
    app.context_sections.workspace_view = context_sections::WorkspaceView::Files;
    app.sidebar_model = sidebar::test_support::panel_model();
    app.sidebar_state = sidebar::test_support::panel_state(&app.sidebar_model);
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    let focus = app
        .update_sidebar(SidebarAction::ToggleFilesFilter { key: key.clone() })
        .continue_value()
        .expect("the bound worktree accepts the filter action");
    let mut cache = Cache::new();
    // Start a key in the shell and give the inspector focus before key-up.
    let down = keyboard::key::Named::ArrowDown;
    let code = keyboard::key::Code::ArrowDown;
    let _ = pane_keyboard(
        &app,
        card,
        size,
        &mut cache,
        Task::none(),
        &[Event::Keyboard(KeyPress::named(down).code(code).event())],
    );
    let release = |key: keyboard::Key, code| {
        Event::Keyboard(keyboard::Event::KeyReleased {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
        })
    };
    let mut typed = KeyPress::character("m")
        .code(keyboard::key::Code::KeyM)
        .event();
    if let keyboard::Event::KeyPressed { text, .. } = &mut typed {
        *text = Some("m".into());
    }
    let enter = Event::Keyboard(
        KeyPress::named(keyboard::key::Named::Enter)
            .code(keyboard::key::Code::Enter)
            .event(),
    );
    let (messages, focused) = pane_keyboard(
        &app,
        card,
        size,
        &mut cache,
        focus,
        &[
            release(keyboard::Key::Named(down), code),
            Event::Keyboard(typed),
            release(
                keyboard::Key::Character("m".into()),
                keyboard::key::Code::KeyM,
            ),
            enter,
        ],
    );
    assert_eq!(
        focused,
        Some(sidebar::files_filter_focus_id_for(
            sidebar::PanelScope::Pane(card),
            &key
        ))
    );
    assert!(
        messages.iter().any(|message| matches!(
            message,
            Message::InspectorSidebar(id, SidebarAction::FilesQueryChanged { query, .. })
                if *id == card && query == "m"
        )),
        "{messages:?}"
    );

    // A later key on the same connection proves the shell still works
    // and bounds the check for leaked input without a timing assumption.
    let backspace = Event::Keyboard(
        KeyPress::named(keyboard::key::Named::Backspace)
            .code(keyboard::key::Code::Backspace)
            .event(),
    );
    let _ = pane_input(
        &app,
        card,
        size,
        &mut cache,
        Task::none(),
        &[
            Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
            Event::Mouse(iced::mouse::Event::ButtonReleased(
                iced::mouse::Button::Left,
            )),
            backspace,
        ],
        iced::mouse::Cursor::Available(iced::Point::new(150.0, 100.0)),
    );
    use crate::terminal::{KeyAction, TerminalKey};
    for expected in [
        (TerminalKey::ArrowDown, KeyAction::Press),
        (TerminalKey::ArrowDown, KeyAction::Release),
        (TerminalKey::Backspace, KeyAction::Press),
    ] {
        loop {
            match peer.observed.recv_timeout(Duration::from_secs(3)).unwrap() {
                ObservedInput::Connect => {}
                ObservedInput::Key(key) => {
                    assert_eq!((key.key, key.action), expected);
                    break;
                }
                other => panic!("filter input reached the shell: {other:?}"),
            }
        }
    }
}

#[test]
fn captured_terminal_copy_key_does_not_cancel_its_own_reply() {
    use cagents_ui_transcript::chat_ui::text_copy::isolated_context;
    use iced::runtime::{UserInterface, user_interface::Cache};
    use iced::{Event, Size, mouse};

    let _context = isolated_context();
    let (mut app, card, mut peer) = fixture();
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let handle = peer.handle.clone();
    let terminal = |select_all_request| {
        TerminalWidget::new(handle.clone())
            .model_focused(true)
            .select_all_request(select_all_request)
            .on_copy(move |range| terminal_ui::copy_selection(card, range))
    };
    let size = Size::new(500.0, 500.0);
    // Only a request made while the terminal is mounted selects.
    let mounted = UserInterface::build(terminal(0), size, Cache::new(), &mut renderer).into_cache();
    let mut ui = UserInterface::build(terminal(1), size, mounted, &mut renderer);
    let event = keyboard::Event::KeyPressed {
        key: keyboard::Key::Character("c".into()),
        modified_key: keyboard::Key::Character("C".into()),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyC),
        location: keyboard::Location::Standard,
        modifiers: if cfg!(target_os = "macos") {
            keyboard::Modifiers::LOGO
        } else {
            keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT
        },
        text: None,
        repeat: false,
    };
    let mut messages = Vec::new();
    let (_, statuses) = ui.update(
        &[Event::Keyboard(event.clone())],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut iced::advanced::clipboard::Null,
        &mut messages,
    );
    assert_eq!(statuses, [iced::event::Status::Captured]);
    let [copy] = messages.try_into().expect("one terminal copy from the key");
    drop(app.update(copy));
    let request = receive_copy_request(&peer);
    app.refresh_ui.focused = false;
    drop(app.update(Message::KeyEvent {
        event,
        captured: true,
    }));
    reset();
    let task = reply_to_copy(&mut app, card, &mut peer, request);
    assert_eq!(counts(), (0, 0));
    assert_eq!(clipboard_writes(task), ["terminal output"]);
    assert!(app.terminal_ui.find[&card].pending_copy.is_none());
}

#[tokio::test]
async fn grid_output_still_schedules_live_find_refresh() {
    use cosmic::iced::futures::StreamExt;
    let (mut app, card, mut peer) = fixture();
    app.terminal_ui.find.entry(card).or_default().open = true;
    drop(app.handle_terminal_find(terminal_ui::Action::Query(card, "needle".into())));
    reset();
    let generation = peer.publish(None);
    let task = app.update(Message::TerminalWake { card, generation });
    assert_eq!(counts(), (0, 0));
    let mut stream = iced::runtime::task::into_stream(task).expect("Find timer retained");
    let refreshed = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(action) = stream.next().await {
            if matches!(action, iced::runtime::Action::Output(cosmic::Action::App(
                Message::TerminalFind(terminal_ui::Action::Refresh(target, _))
            )) if target == card)
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(refreshed);
}

#[test]
fn root_exit_keeps_the_live_descendant_surface_and_controls() {
    let (mut app, card, mut peer) = fixture();
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::Exited {
            exit_code: 0,
            signal: None,
            intentional: false,
        }),
    );
    assert_eq!(counts(), (0, 0));
    assert!(app.ended_terminal(card).is_none());
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::TitleChanged {
            title: "descendant still alive".into(),
        }),
    );
    assert_eq!(
        app.card_state(card).unwrap().title,
        "descendant still alive"
    );
    assert!(
        app.card_chrome[&card]
            .title
            .starts_with("descendant still alive")
    );
    assert_eq!((counts(), CHROME_SYNCS.get()), ((0, 0), 1));
}

fn deliver_control_failure(app: &mut Cagents, card: CardId, peer: &Peer, expected: &str) {
    let events = peer.handle.events();
    let deadline = Instant::now() + Duration::from_secs(3);
    while events.is_empty() {
        assert!(Instant::now() < deadline, "hosted control failure");
        thread::sleep(Duration::from_millis(1));
    }
    drop(app.update(Message::TerminalWake {
        card,
        generation: peer.handle.generation(),
    }));
    assert_eq!(counts(), (1, 1));
    // The refusal itself is the details behind a plain headline.
    assert!(app.notices.entries.iter().any(|notice| {
        notice.notice.message == expected
            || notice
                .notice
                .details
                .as_deref()
                .is_some_and(|details| details.contains(expected))
    }));
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
}

#[test]
fn terminal_search_failure_leaves_copy_pending() {
    use cagents_ui_transcript::chat_ui::text_copy::isolated_context;
    let _context = isolated_context();
    for worker_failure in [false, true] {
        let (mut app, card, mut peer) = fixture();
        click_copy_menu(&mut app, card);
        let request = receive_copy_request(&peer);
        peer.reject_next_search
            .store(!worker_failure, Ordering::Relaxed);
        drop(app.update(Message::TerminalFind(terminal_ui::Action::Query(
            card,
            "needle".into(),
        ))));
        if worker_failure {
            peer.publish(Some(WireTerminalEvent::Error {
                operation: "search terminal".into(),
                message: "fixture search refused".into(),
            }));
        }
        reset();
        deliver_control_failure(&mut app, card, &peer, "fixture search refused");
        assert_eq!(
            clipboard_writes(reply_to_copy(&mut app, card, &mut peer, request)),
            ["terminal output"]
        );
    }
}

#[test]
fn terminal_copy_failure_clears_only_its_own_request() {
    use cagents_ui_transcript::chat_ui::text_copy::isolated_context;
    let _context = isolated_context();
    for worker_failure in [false, true] {
        for superseded in [false, true] {
            let (mut app, card, mut peer) = fixture();
            peer.reject_next_copy
                .store(!worker_failure, Ordering::Relaxed);
            click_copy_menu(&mut app, card);
            let failed = receive_copy_request(&peer);
            let newer = superseded.then(|| {
                click_copy_menu(&mut app, card);
                receive_copy_request(&peer)
            });
            if worker_failure {
                peer.publish(Some(WireTerminalEvent::ClipboardError {
                    request: failed,
                    message: "fixture copy refused".into(),
                }));
            }
            reset();
            deliver_control_failure(&mut app, card, &peer, "fixture copy refused");
            // The terminal's own refusal stays beneath a plain headline.
            assert!(
                !worker_failure
                    || app.notices.entries.iter().any(|entry| {
                        entry.notice.message.starts_with("Couldn't copy from")
                            && entry.notice.details.as_deref() == Some("fixture copy refused")
                    })
            );
            assert_eq!(
                app.terminal_ui.find[&card]
                    .pending_copy
                    .as_ref()
                    .map(|pending| pending.request),
                newer
            );
            assert!(clipboard_writes(reply_to_copy(&mut app, card, &mut peer, failed)).is_empty());
            if let Some(newer) = newer {
                assert_eq!(
                    clipboard_writes(reply_to_copy(&mut app, card, &mut peer, newer)),
                    ["terminal output"]
                );
            }
        }
    }
}

#[test]
fn confirmed_host_proof_refreshes_uncertain_terminal_metadata() {
    let (mut app, card, mut peer) = fixture();
    app.terminal_close_state
        .uncertain_proofs
        .insert(card, peer.handle.proof().unwrap());
    apply(&mut app, card, &mut peer, None);
    assert_eq!(counts(), (1, 1));
    assert!(
        !app.terminal_close_state
            .uncertain_proofs
            .contains_key(&card)
    );
    reset();
    apply(&mut app, card, &mut peer, None);
    assert_eq!(counts(), (0, 0));
}

#[test]
fn indexed_owners_preserve_duplicate_rows_folder_precedence_and_explicit_filing() {
    use crate::{
        agent::{Activity, ActivityState, Provider},
        model::{ProjectKind, WorktreeId},
        repository::RepositoryId,
        sidebar::{SidebarProject, SidebarWorktree},
    };
    let mut app = super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let root = card_directory(app.card_state(card).unwrap())
        .unwrap()
        .to_path_buf();
    let nested = root.join("nested-owner");
    let first = ProjectId::new();
    let second = ProjectId::new();
    let first_row = WorktreeId::new();
    let second_row = WorktreeId::new();
    let nested_row = WorktreeId::new();
    fn row(id: WorktreeId, path: PathBuf) -> SidebarWorktree {
        SidebarWorktree::new(id, path, None, false, false, None, None, None)
    }
    *app.sidebar_model.projects = vec![
        SidebarProject::new(
            first,
            RepositoryId::new(),
            "Folder".into(),
            root.clone(),
            vec![row(first_row, root.clone())],
            vec![],
        )
        .with_kind(ProjectKind::Folder),
        SidebarProject::new(
            second,
            RepositoryId::new(),
            "Repository".into(),
            root.clone(),
            vec![
                row(second_row, root.clone()),
                row(nested_row, nested.clone()),
            ],
            vec![],
        ),
    ];
    let folder = app.sidebar_model.projects[0].folder_key().unwrap();
    let working = Activity::new(Provider::Claude, ActivityState::Working);
    app.sidebar_state.set_card_activity(card, working);
    app.sidebar_state.observe_card_update(card);
    drop(app.resize_main_window(1200.0, 800.0));
    assert_eq!(
        app.sidebar_state.agent_activity(first, folder.worktree_id),
        Some(ActivityState::Working)
    );
    assert_eq!(app.sidebar_state.agent_activity(first, first_row), None);
    assert_eq!(app.sidebar_state.agent_activity(second, second_row), None);
    assert!(app.sidebar_state.worktree_has_panes(first, first_row));
    assert!(app.sidebar_state.worktree_has_panes(second, second_row));
    app.worktree_owners.insert(card, nested.clone());
    Arc::make_mut(&mut app.durable)
        .card_scopes
        .insert(card, root.clone());
    drop(app.resize_main_window(1200.0, 800.0));
    assert_eq!(
        app.sidebar_state.agent_activity(first, folder.worktree_id),
        None
    );
    assert_eq!(
        app.sidebar_state.agent_activity(second, nested_row),
        None,
        "ambiguous durable filing retains the current conversation projection policy"
    );
    assert!(!app.sidebar_state.worktree_has_panes(first, first_row));
    assert!(app.sidebar_state.worktree_has_panes(second, nested_row));
    Arc::make_mut(&mut app.durable).card_scopes.remove(&card);
    drop(app.resize_main_window(1200.0, 800.0));
    assert_eq!(
        app.sidebar_state.agent_activity(second, nested_row),
        Some(ActivityState::Working)
    );
    assert!(app.sidebar_state.has_agent_update(second, nested_row));
    assert!(!app.sidebar_state.worktree_has_panes(first, first_row));
    assert!(app.sidebar_state.worktree_has_panes(second, nested_row));
    Arc::make_mut(&mut app.durable)
        .channels
        .push(crate::model::ProjectChannel {
            id: crate::model::ChannelId::new(),
            project_id: second,
            title: "Channeled".into(),
            title_source: Default::default(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    drop(app.resize_main_window(1200.0, 800.0));
    assert!(!app.sidebar_state.worktree_has_panes(second, nested_row));
    assert_eq!(app.sidebar_state.agent_activity(second, nested_row), None);
    assert!(app.sidebar_state.has_card_update(card));
    Arc::make_mut(&mut app.durable).channels.clear();
    app.worktree_owners.remove(&card);
    Arc::make_mut(&mut app.durable).card_scopes.remove(&card);
    app.known_worktree_roots.clear();
    for project in &mut app.sidebar_model.projects {
        project.worktrees.clear();
    }
    if let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind {
        session.launch.working_directory = root.join("unregistered-child");
    }
    drop(app.resize_main_window(1200.0, 800.0));
    assert!(app.known_worktree_roots.contains(&root));
    assert_eq!(app.worktree_owners.get(&card), Some(&root));
    assert_eq!(
        app.sidebar_state.agent_activity(first, folder.worktree_id),
        Some(ActivityState::Working),
        "a loaded Folder establishes its boundary without selection"
    );
    assert!(
        app.sidebar_state
            .has_agent_update(first, folder.worktree_id)
    );
    assert!(app.sidebar_state.has_card_update(card));
    assert_eq!(app.sidebar_state.card_activity(card), Some(working));

    // The boundary is still a component-aware ancestor, not a catch-all
    // destination for a terminal outside any loaded Folder/worktree.
    let outside = root.parent().unwrap().join(format!(
        "{}-outside-loaded-folder",
        root.file_name().unwrap().to_string_lossy()
    ));
    assert!(!outside.starts_with(&root));
    app.worktree_owners.remove(&card);
    if let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind {
        session.launch.working_directory = outside.clone();
    }
    drop(app.resize_main_window(1200.0, 800.0));
    assert_eq!(
        app.card_worktree(app.card_state(card).unwrap()),
        Some(outside.as_path())
    );
    assert_eq!(
        app.sidebar_state.agent_activity(first, folder.worktree_id),
        None
    );
    assert!(
        !app.sidebar_state
            .has_agent_update(first, folder.worktree_id)
    );
    assert!(app.sidebar_state.has_card_update(card));
    assert_eq!(app.sidebar_state.card_activity(card), Some(working));
}

#[test]
fn equal_full_reads_and_view_acknowledgements_reconcile_but_stale_reads_do_not() {
    use crate::workspace_model::{
        ModelEdit, WorkspaceModel,
        delta::{EditEffects, EditReceipt},
        views::{Change, Scope, View},
    };
    use workspace_model_sync::test_server;
    let mut app = super::tests::context_inspector_test_app(false);
    let scope = Scope::Worktree {
        repository: "/fixture/.git".into(),
        path: "/fixture".into(),
    };
    let view = View {
        revision: 1,
        ..View::empty(scope.clone())
    };
    let model = WorkspaceModel {
        identity: uuid::Uuid::new_v4(),
        sequence: 3,
        views: vec![view.clone()],
        ..WorkspaceModel::default()
    };
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        test_server::connected(model.clone()),
    ))));
    reset();
    let durable = Arc::clone(&app.durable);
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        workspace_model_sync::ModelUpdate::Read(model.clone()),
    ))));
    assert_eq!(counts(), (1, 1), "equal models can repair local projection");
    assert_eq!(durable.channels, app.durable.channels);
    reset();
    let mut stale = model.clone();
    stale.sequence -= 1;
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        workspace_model_sync::ModelUpdate::Read(stale),
    ))));
    assert_eq!(counts(), (0, 0));
    let receipt = test_server::published(
        ModelEdit::ChangeView {
            scope,
            operation: uuid::Uuid::new_v4(),
            expected_revision: view.revision,
            change: Change::Move {
                id: CardId::new(),
                before: None,
            },
        }
        .into(),
        EditReceipt {
            identity: model.identity,
            sequence: model.sequence,
            effects: EditEffects::default(),
        },
        vec![view],
    );
    drop(app.update(Message::WorkspaceModelObserved(Box::new(receipt))));
    assert_eq!(
        counts(),
        (1, 1),
        "equal contents cannot suppress the acknowledgement handler"
    );
}

#[test]
fn an_agents_edge_does_not_hide_the_same_sequence_full_inventory() {
    use crate::{
        agent::Provider,
        agent_execution::{Agent, Origin, Spec, Surface, Target},
        workspace_model::{
            ModelEdit, WorkspaceModel,
            delta::{EditEffects, ViewRevision},
            views::{Scope, View},
        },
    };
    use workspace_model_sync::test_server;
    let mut app = super::tests::context_inspector_test_app(false);
    let scope = Scope::Worktree {
        repository: "/fixture/.git".into(),
        path: "/fixture/missing-checkout".into(),
    };
    let model = WorkspaceModel {
        identity: uuid::Uuid::new_v4(),
        sequence: 3,
        views: vec![View {
            revision: 1,
            ..View::empty(scope.clone())
        }],
        ..WorkspaceModel::default()
    };
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        test_server::connected(model.clone()),
    ))));
    // The host announces compaction as an execution edge. It proves the
    // missing checkout view retired, without carrying a complete agent inventory.
    let edge = test_server::observed(
        &model,
        4,
        ModelEdit::AgentsChanged,
        EditEffects {
            views: vec![ViewRevision {
                scope,
                before: Some(1),
                after: None,
            }],
            ..EditEffects::default()
        },
    );
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));
    assert_eq!(app.workspace_model.sequence, 4);
    assert!(app.workspace_model.agents.is_empty());
    assert!(app.workspace_model.views.is_empty());
    let mut full = app.workspace_model.clone();
    let path = PathBuf::from("/inventory-fixture");
    full.agents.push(Agent {
        id: crate::model::AgentId::new(),
        name: None,
        origin: Origin::User,
        spec: Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: path.clone(),
                directory: path.clone(),
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: Scope::Worktree {
            repository: path.clone(),
            path,
        },
        session: None,
        console: None,
        created_ms: 0,
        closed: true,
    });
    reset();
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        workspace_model_sync::ModelUpdate::Read(full.clone()),
    ))));
    assert_eq!(app.workspace_model, full);
    assert_eq!(
        counts(),
        (1, 1),
        "the edge did not provide a complete inventory"
    );
    reset();
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        workspace_model_sync::ModelUpdate::Read(full),
    ))));
    assert_eq!(
        counts(),
        (1, 1),
        "equal inventory still reconciles local state"
    );
}

#[test]
fn older_complete_inventory_after_newer_metadata_edge_still_projects() {
    use crate::workspace_model::{
        ModelEdit, ModelProject, WorkspaceModel,
        delta::EditEffects,
        views::{Scope, View},
    };
    use workspace_model_sync::test_server;
    let mut app = super::tests::context_inspector_test_app(false);
    let initial = WorkspaceModel {
        identity: uuid::Uuid::new_v4(),
        sequence: 3,
        ..WorkspaceModel::default()
    };
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        test_server::connected(initial.clone()),
    ))));
    let project = ModelProject {
        repository: "/metadata-fixture".into(),
        name: "Metadata fixture".into(),
        kind: ProjectKind::Folder,
        ordinal: 1,
    };
    let edge = test_server::observed(
        &initial,
        5,
        ModelEdit::OpenProject {
            repository: project.repository.clone(),
            name: project.name.clone(),
            kind: project.kind,
        },
        EditEffects {
            projects: vec![project.clone()],
            ..EditEffects::default()
        },
    );
    drop(app.update(Message::WorkspaceModelObserved(Box::new(edge))));
    let mut inventory = initial;
    inventory.sequence = 4;
    inventory
        .views
        .push(View::empty(Scope::Channel(crate::model::ChannelId::new())));
    reset();
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        workspace_model_sync::ModelUpdate::Read(inventory.clone()),
    ))));
    assert_eq!(app.workspace_model.sequence, 5);
    assert_eq!(app.workspace_model.views, inventory.views);
    assert_eq!(app.workspace_model.projects, vec![project]);
    assert_eq!(app.shared_views.snapshot_sequence, 4);
    assert_eq!(
        counts(),
        (1, 1),
        "new collection evidence must reach projection"
    );
    reset();
    inventory.sequence = 3;
    inventory.views.clear();
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        workspace_model_sync::ModelUpdate::Read(inventory),
    ))));
    assert_eq!(app.workspace_model.views.len(), 1);
    assert_eq!(
        counts(),
        (0, 0),
        "inventory older than the complete snapshot is stale"
    );
}

#[test]
fn refused_optimistic_channel_title_is_restored_by_equal_authoritative_read() {
    use crate::{
        model::{ChannelId, ChannelTitleSource, ProjectChannel},
        repository::RepositoryId,
        sidebar::SidebarProject,
        workspace_model::{
            ModelChannel, WorkspaceModel,
            views::{Pane, Scope, View},
        },
    };

    // Also cover a source-only upgrade: equal captions do not make an invalid
    // Provider attribution authoritative after a refused suggestion.
    for suggested in ["Refused provider title", "Original prompt title"] {
        let mut app = super::tests::context_inspector_test_app(true);
        let project = ProjectId::new();
        let channel = ChannelId::new();
        let repository = PathBuf::from("/title-refusal-fixture/.git");
        let mut chat = app.durable.cards[0].clone();
        chat.id = CardId::new();
        chat.kind = CardKind::Chat(crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: crate::model::TerminalId::new(),
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Omp,
                recipe: crate::model::LaunchRecipe {
                    unset_environment: Default::default(),
                    program: "/bin/sh".into(),
                    arguments: Vec::new(),
                    working_directory: "/title-refusal-fixture".into(),
                    environment: Default::default(),
                },
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: None,
        });
        let pane = Pane::from_card(&chat, Some(repository.clone())).unwrap();
        let card = chat.id;
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(chat);
        durable.channels.push(ProjectChannel {
            id: channel,
            project_id: project,
            title: "Original prompt title".into(),
            title_source: ChannelTitleSource::Prompt,
            ordinal: 1,
            shared: true,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "Title refusal fixture".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        ));
        let authoritative = WorkspaceModel {
            identity: uuid::Uuid::new_v4(),
            sequence: 3,
            channels: vec![ModelChannel {
                id: channel,
                repository,
                title: "Original prompt title".into(),
                title_source: ChannelTitleSource::Prompt,
                ordinal: 1,
                checkout: None,
                internal: false,
                agent_title: None,
            }],
            views: vec![View {
                scope: Scope::Channel(channel),
                revision: 1,
                panes: vec![pane],
                retired: Vec::new(),
                chat_pane_successions: Vec::new(),
            }],
            ..WorkspaceModel::default()
        };
        app.workspace_model = authoritative.clone().into();
        app.shared_views.snapshot_sequence = authoritative.sequence;
        app.refresh_sidebar_channels();

        // Use the actual optimistic production path, including its persist and
        // row refresh, then deliver the publisher's refusal Read via App update.
        assert!(app.suggest_channel_title(card, suggested.into(), ChannelTitleSource::Provider));
        assert_eq!(app.workspace_model, authoritative);
        assert_eq!(app.durable.channels[0].title, suggested);
        assert_eq!(
            app.durable.channels[0].title_source,
            ChannelTitleSource::Provider
        );
        assert_eq!(app.sidebar_model.projects[0].channels[0].title, suggested);
        let optimistic = app.persistent_workspace();
        assert_eq!(optimistic.channels[0].title, suggested);
        assert_eq!(
            optimistic.channels[0].title_source,
            ChannelTitleSource::Provider
        );

        reset();
        drop(app.update(Message::WorkspaceModelObserved(Box::new(
            workspace_model_sync::ModelUpdate::Read(authoritative.clone()),
        ))));
        assert_eq!(counts(), (1, 1), "equal Read must repair local optimism");
        assert_eq!(app.workspace_model, authoritative);
        assert_eq!(app.durable.channels[0].title, "Original prompt title");
        assert_eq!(
            app.durable.channels[0].title_source,
            ChannelTitleSource::Prompt
        );
        assert_eq!(
            app.sidebar_model.projects[0].channels[0].title,
            "Original prompt title"
        );
        let restored = app.persistent_workspace();
        assert_eq!(restored.channels[0].title, "Original prompt title");
        assert_eq!(
            restored.channels[0].title_source,
            ChannelTitleSource::Prompt
        );
        assert!(!Arc::ptr_eq(&optimistic, &restored));
        assert_eq!(
            optimistic.channels[0].title_source,
            ChannelTitleSource::Provider
        );
    }
}

#[test]
fn unchanged_agent_output_reuses_ownership_and_topology_rebinds_attention() {
    use crate::{
        agent::{Activity, ActivityState, Provider},
        model::WorktreeId,
        repository::RepositoryId,
        sidebar::{SidebarProject, SidebarWorktree},
    };
    let (mut app, card, mut peer) = fixture();
    let root = card_directory(app.card_state(card).unwrap())
        .unwrap()
        .to_path_buf();
    let first = ProjectId::new();
    let first_row = WorktreeId::new();
    let second = ProjectId::new();
    let second_row = WorktreeId::new();
    let project = |id, row| {
        SidebarProject::new(
            id,
            RepositoryId::new(),
            "Agent output ownership".into(),
            root.clone(),
            vec![SidebarWorktree::new(
                row,
                root.clone(),
                None,
                false,
                false,
                None,
                None,
                None,
            )],
            vec![],
        )
    };
    *app.sidebar_model.projects = vec![project(first, first_row)];
    app.worktree_owners.remove(&card);
    Arc::make_mut(&mut app.durable).card_scopes.remove(&card);
    app.known_worktree_roots.clear();
    for index in 0..200 {
        app.known_worktree_roots
            .insert(PathBuf::from(format!("/agent-output-fixture/root-{index}")));
    }
    // Output from a background window remains unread; no focus or navigation
    // action is needed to exercise its real sidebar ownership.
    app.refresh_ui.focused = false;
    let working = Activity::new(Provider::Claude, ActivityState::Working);
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::AgentActivityChanged {
            activity: Some(working),
        }),
    );
    assert_eq!(app.sidebar_state.card_activity(card), Some(working));
    assert_eq!(
        app.sidebar_state.agent_activity(first, first_row),
        Some(ActivityState::Working)
    );
    apply(&mut app, card, &mut peer, Some(WireTerminalEvent::Bell));
    assert!(app.sidebar_state.has_agent_update(first, first_row));
    let proof = peer.handle.proof();
    let durable = Arc::clone(&app.durable);
    reset();
    for _ in 0..32 {
        apply(&mut app, card, &mut peer, None);
    }
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::AgentActivityChanged {
            activity: Some(working),
        }),
    );
    assert_eq!(OWNER_RESOLUTIONS.get(), 0);
    assert_eq!(counts(), (0, 0));
    assert!(Arc::ptr_eq(&durable, &app.durable));
    assert_eq!(peer.handle.proof(), proof);
    assert_eq!(app.sidebar_state.card_activity(card), Some(working));
    assert!(app.sidebar_state.has_agent_update(first, first_row));

    // OSC cwd is live metadata, not a new launch/filing authority. It still
    // runs the structural tail without moving this unchanged activity.
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::WorkingDirectoryChanged {
            path: root.join("shell-only-directory"),
        }),
    );
    assert_eq!(counts(), (1, 1));
    assert_eq!(OWNER_RESOLUTIONS.get(), 0);
    assert_eq!(
        app.sidebar_state.agent_activity(first, first_row),
        Some(ActivityState::Working)
    );
    assert!(app.sidebar_state.has_agent_update(first, first_row));

    // A real structural update rebinds both cached activity and unread
    // attention even though no new activity event arrives from the terminal.
    *app.sidebar_model.projects = vec![project(second, second_row)];
    drop(app.resize_main_window(1200.0, 800.0));
    assert_eq!(app.sidebar_state.agent_activity(first, first_row), None);
    assert!(!app.sidebar_state.has_agent_update(first, first_row));
    assert_eq!(
        app.sidebar_state.agent_activity(second, second_row),
        Some(ActivityState::Working)
    );
    assert!(app.sidebar_state.has_agent_update(second, second_row));
    reset();
    apply(&mut app, card, &mut peer, None);
    assert_eq!(OWNER_RESOLUTIONS.get(), 0);
    assert_eq!(counts(), (0, 0));
    assert!(app.sidebar_state.has_agent_update(second, second_row));

    // Actual agent transitions must still use the current owner and publish
    // their existing activity/unread semantics after the unchanged fast path.
    for state in [
        ActivityState::Waiting,
        ActivityState::Working,
        ActivityState::Idle,
    ] {
        reset();
        apply(
            &mut app,
            card,
            &mut peer,
            Some(WireTerminalEvent::AgentActivityChanged {
                activity: Some(Activity { state, ..working }),
            }),
        );
        assert!(OWNER_RESOLUTIONS.get() > 0, "{state:?}");
        assert_eq!(counts(), (1, 1), "{state:?}");
        assert_eq!(
            app.sidebar_state.card_activity(card),
            Some(Activity { state, ..working }),
            "exact per-card activity survives every transition, including Idle"
        );
        // Worktree attention aggregates Working/Waiting, not idle agents.
        // Idle remains an exact per-card observation and does not read news.
        assert_eq!(
            app.sidebar_state.agent_activity(second, second_row),
            matches!(state, ActivityState::Working | ActivityState::Waiting).then_some(state)
        );
        assert_eq!(app.sidebar_state.agent_activity(first, first_row), None);
        assert!(!app.sidebar_state.has_agent_update(first, first_row));
        assert!(app.sidebar_state.has_agent_update(second, second_row));
        assert_eq!(peer.handle.proof(), proof);
    }
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
}

#[test]
fn rejected_paste_keeps_the_actual_app_surface_proof_output_and_next_control() {
    let (mut app, card, mut peer) = fixture();
    let proof = peer.handle.proof().unwrap();
    let continuity = terminal_continuity(app.card_state(card)).unwrap().clone();
    let recovery_attempts = app.terminal_recovery.recovery_attempts.clone();
    let uncertain = app.terminal_close_state.uncertain_proofs.clone();
    let mut requests = peer.observed.try_iter().collect::<Vec<_>>();
    peer.reject_next_paste.store(true, Ordering::Relaxed);
    app.settings.confirm_multiline_paste = false;
    drop(app.update(Message::TerminalFind(terminal_ui::Action::Paste(
        card,
        "refused original input".into(),
    ))));
    // The normal user Paste update performs its existing projection. Measure
    // only the following typed rejection wake, not that setup work.
    let durable = Arc::clone(&app.durable);
    reset();
    let events = peer.handle.events();
    let deadline = Instant::now() + Duration::from_secs(3);
    while events.is_empty() {
        assert!(Instant::now() < deadline, "actual correlated paste refusal");
        thread::sleep(Duration::from_millis(1));
    }
    drop(app.update(Message::TerminalWake {
        card,
        generation: peer.handle.generation(),
    }));
    assert_eq!(counts(), (0, 0), "rejection changes only a notice");
    assert!(Arc::ptr_eq(&durable, &app.durable));
    assert_eq!(terminal_continuity(app.card_state(card)), Some(&continuity));
    assert_eq!(app.terminal_recovery.recovery_attempts, recovery_attempts);
    assert_eq!(app.terminal_close_state.uncertain_proofs, uncertain);
    assert!(
        matches!(app.cards.get(&card), Some(CardRuntime::Terminal(surface))
        if surface.terminal_id() == peer.handle.terminal_id() && surface.host_proof() == Some(proof.clone()))
    );
    assert!(app.ended_terminal(card).is_none());
    assert!(app.notices.entries.iter().any(|entry| {
        entry.notice.severity == NoticeSeverity::Warning
            && entry
                .notice
                .details
                .as_deref()
                .is_some_and(|details| details.contains("input queue is full"))
            && entry.notice.message.contains("try again")
    }));
    // New output is delivered by this same open socket after the refused
    // command, and a distinct user command still reaches that exact peer.
    let generation = peer.publish(None);
    drop(app.update(Message::TerminalWake { card, generation }));
    assert_eq!(peer.handle.snapshot().generation, generation);
    peer.handle.input(b"after refusal".to_vec()).unwrap();
    loop {
        let request = peer.observed.recv_timeout(Duration::from_secs(3)).unwrap();
        let done = matches!(&request, ObservedInput::Input(bytes) if bytes == b"after refusal");
        requests.push(request);
        if done {
            break;
        }
    }
    requests.extend(peer.observed.try_iter());
    assert_eq!(
        requests
            .iter()
            .filter(|r| matches!(r, ObservedInput::Connect))
            .count(),
        1
    );
    assert_eq!(
        requests
            .iter()
            .filter(|r| matches!(r, ObservedInput::Paste(text)
        if text == "refused original input"))
            .count(),
        1,
        "never automatically replay refused input"
    );
    assert!(
        !peer.worker.as_ref().unwrap().is_finished(),
        "the same connection survives"
    );
    assert_eq!(peer.handle.proof(), Some(proof));
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
}

#[test]
fn delayed_input_rejection_cannot_replace_a_newer_fatal_or_completed_terminal_outcome() {
    for completed in [false, true] {
        let (mut app, card, mut peer) = fixture();
        peer.reject_next_paste.store(true, Ordering::Relaxed);
        // A real server event precedes the correlated rejection on this same
        // framed connection. This also models a coalesced rejection released
        // after an already queued, newer terminal outcome.
        let outcome = if completed {
            WireTerminalEvent::Completed {
                exit_code: 7,
                signal: None,
                intentional: false,
            }
        } else {
            WireTerminalEvent::Error {
                operation: "read PTY".into(),
                message: "fixture fatal outcome".into(),
            }
        };
        let generation = peer.publish(Some(outcome));
        peer.handle
            .paste("stale input", crate::terminal::PasteOrigin::Clipboard)
            .unwrap();
        loop {
            let request = peer.observed.recv_timeout(Duration::from_secs(3)).unwrap();
            if matches!(request, ObservedInput::Paste(ref text) if text == "stale input") {
                break;
            }
        }
        let events = peer.handle.events();
        let deadline = Instant::now() + Duration::from_secs(3);
        while events.len() < 2 {
            assert!(
                Instant::now() < deadline,
                "both actual terminal events must arrive"
            );
            thread::yield_now();
        }
        app.status = Some(TransientNotice::warning(
            Raised::Background,
            "preserve existing notice",
        ));
        drop(app.update(Message::TerminalWake { card, generation }));
        if completed {
            assert!(app.ended_terminal(card).is_some());
            assert!(app.notices.entries.iter().any(|entry| {
                entry.notice.severity == NoticeSeverity::Error
                    && entry
                        .notice
                        .message
                        .contains("exited with an error (status 7)")
            }));
        } else {
            assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
            assert!(app.notices.entries.iter().any(|entry| {
                entry.notice.severity == NoticeSeverity::Error
                    && entry
                        .notice
                        .details
                        .as_deref()
                        .is_some_and(|details| details.contains("fixture fatal outcome"))
            }));
        }
        assert!(
            !app.notices
                .entries
                .iter()
                .any(|entry| entry.notice.message.contains("couldn't take that input"))
        );
    }
}

#[test]
fn input_notice_preserves_the_actual_live_app_original_and_next_input() {
    let (mut app, card, mut peer) = fixture();
    let proof = peer.handle.proof().unwrap();
    let continuity = terminal_continuity(app.card_state(card)).unwrap().clone();
    let recovery_attempts = app.terminal_recovery.recovery_attempts.clone();
    let uncertain = app.terminal_close_state.uncertain_proofs.clone();
    let mut requests = peer.observed.try_iter().collect::<Vec<_>>();
    peer.handle.input(b"accepted prefix".to_vec()).unwrap();
    loop {
        let request = peer.observed.recv_timeout(Duration::from_secs(3)).unwrap();
        let accepted =
            matches!(&request, ObservedInput::Input(bytes) if bytes == b"accepted prefix");
        requests.push(request);
        if accepted {
            break;
        }
    }
    let durable = Arc::clone(&app.durable);
    reset();
    const MESSAGE: &str = "Unsent input was canceled. Previously sent input was preserved.";
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::InputNotice {
            operation: "cancel terminal input".into(),
            message: MESSAGE.into(),
        }),
    );
    assert_eq!(counts(), (0, 0), "input notice changes only presentation");
    assert!(Arc::ptr_eq(&durable, &app.durable));
    assert_eq!(terminal_continuity(app.card_state(card)), Some(&continuity));
    assert_eq!(app.terminal_recovery.recovery_attempts, recovery_attempts);
    assert_eq!(app.terminal_close_state.uncertain_proofs, uncertain);
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(surface))
            if surface.terminal_id() == peer.handle.terminal_id()
                && surface.host_proof() == Some(proof.clone())
    ));
    assert!(app.ended_terminal(card).is_none());
    // Said in plain words, naming the pane, with the terminal's own report as
    // the details.
    assert!(app.notices.entries.iter().any(|entry| {
        entry.notice.severity == NoticeSeverity::Warning
            && entry.notice.message.starts_with("Interrupting ")
            && entry.notice.message.contains("discarded input")
            && entry.notice.key == Some(NoticeKey::Terminal(card, TerminalTopic::Input))
    }));
    // A different output generation and a new user interrupt still use the
    // original open connection; the accepted prefix must never be replayed.
    peer.sequence += 1;
    let generation = peer.sequence;
    let mut output = RenderSnapshot::empty();
    output.generation = generation;
    output.columns = 1;
    output.rows = 1;
    output.scroll.total = 1;
    output.scroll.len = 1;
    output.lines = vec![Arc::new(crate::terminal::RowSnapshot {
        cells: vec![crate::terminal::CellSnapshot {
            text: crate::terminal::CellText::new("Z"),
            ..Default::default()
        }],
        ..Default::default()
    })]
    .into();
    peer.send
        .send(ServerMessage::Snapshot {
            terminal_id: peer.handle.terminal_id(),
            snapshot: TerminalSnapshot::full(&output),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while peer.handle.generation() < generation {
        assert!(
            Instant::now() < deadline,
            "output after the nonfatal notice"
        );
        thread::yield_now();
    }
    drop(app.update(Message::TerminalWake { card, generation }));
    assert_eq!(peer.handle.snapshot().generation, generation);
    assert_eq!(peer.handle.snapshot().lines[0].cells[0].text.as_str(), "Z");
    peer.handle.input(vec![3]).unwrap();
    loop {
        let request = peer.observed.recv_timeout(Duration::from_secs(3)).unwrap();
        let interrupt = matches!(&request, ObservedInput::Input(bytes) if bytes == &[3]);
        requests.push(request);
        if interrupt {
            break;
        }
    }
    requests.extend(peer.observed.try_iter());
    assert_eq!(
        requests
            .iter()
            .filter(|request| matches!(request, ObservedInput::Connect))
            .count(),
        1,
        "the nonfatal notice must not reconnect the original attachment"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| matches!(request,
            ObservedInput::Input(bytes) if bytes == b"accepted prefix"))
            .count(),
        1,
        "never replay previously delivered input"
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| matches!(request,
            ObservedInput::Input(bytes) if bytes == &[3]))
            .count(),
        1,
        "one new user interrupt, no automatic retry"
    );
    assert!(!peer.worker.as_ref().unwrap().is_finished());
    assert_eq!(peer.handle.proof(), Some(proof));
}

#[test]
fn late_input_notice_cannot_replace_a_fatal_or_completed_original() {
    for completed in [false, true] {
        let (mut app, card, mut peer) = fixture();
        let outcome = if completed {
            WireTerminalEvent::Completed {
                exit_code: 7,
                signal: None,
                intentional: false,
            }
        } else {
            // Even identical recovery wording is fatal when the trusted
            // producer classified it as Error. App never matches error text.
            WireTerminalEvent::Error {
                operation: "cancel terminal input".into(),
                message: "Unsent input was canceled. Previously sent input was preserved.".into(),
            }
        };
        peer.publish(Some(outcome));
        let generation = peer.publish(Some(WireTerminalEvent::InputNotice {
            operation: "cancel terminal input".into(),
            message: "late notice must not replace the original outcome".into(),
        }));
        drop(app.update(Message::TerminalWake { card, generation }));
        if completed {
            assert!(app.ended_terminal(card).is_some());
            assert!(app.notices.entries.iter().any(|entry| {
                entry.notice.severity == NoticeSeverity::Error
                    && entry
                        .notice
                        .message
                        .contains("exited with an error (status 7)")
            }));
        } else {
            assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
            assert!(app.notices.entries.iter().any(|entry| {
                entry.notice.severity == NoticeSeverity::Error
                    && entry.notice.details.as_deref().is_some_and(|details| {
                        details.contains("Previously sent input was preserved")
                    })
            }));
        }
        assert!(!app.notices.entries.iter().any(|entry| {
            entry
                .notice
                .details
                .as_deref()
                .is_some_and(|details| details.contains("late notice must not replace"))
                || entry.notice.message.starts_with("Interrupting ")
        }));
    }
}

#[test]
fn a_program_that_leaves_a_process_running_keeps_its_output_on_screen() {
    let (mut app, card, mut peer) = fixture();
    let generation = peer.publish(Some(WireTerminalEvent::Error {
        operation: "wait for processes left running".into(),
        message: "Terminal process cleanup remains unconfirmed".into(),
    }));
    drop(app.update(Message::TerminalWake { card, generation }));
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
    // The pane says it, and nothing else does.
    assert!(app.notices.entries.is_empty());
    assert!(app.ended_terminal(card).is_none());
    assert!(!app.terminal_takes_input(card));
    let Some(crate::app::pane_retention::TerminalFooterProps::LeftRunning {
        headline,
        close_asks: true,
    }) = app.terminal_footer_props(card, false, false)
    else {
        panic!("the footer says what still runs");
    };
    assert!(
        headline.ends_with("ended. Something it started is still running."),
        "{headline}"
    );

    // The end is reported once the process is gone.
    let generation = peer.publish(Some(WireTerminalEvent::Completed {
        exit_code: 0,
        signal: None,
        intentional: false,
    }));
    drop(app.update(Message::TerminalWake { card, generation }));
    assert!(app.ended_terminal(card).is_some());
    assert!(app.terminal_left_running(card).is_none());
    assert!(matches!(
        app.terminal_footer_props(card, false, false),
        Some(crate::app::pane_retention::TerminalFooterProps::Ended(_))
    ));
}

/// A shell's background job keeps the terminal: `sleep 600 &`, then `exit`.
#[test]
fn a_finished_program_whose_terminal_is_still_used_says_so_and_takes_input() {
    let (mut app, card, mut peer) = fixture();
    let (exit_code, signal, intentional) = (0, None, false);
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::Exited {
            exit_code,
            signal: signal.clone(),
            intentional,
        }),
    );
    // It may be ending altogether.
    assert!(app.terminal_left_running(card).is_none());
    let Some(CardRuntime::Terminal(handle)) = app.cards.get(&card) else {
        panic!("the terminal stays");
    };
    let worker = handle.execution_instance();
    let look = |worker| Message::TerminalProgramExited { card, worker };
    drop(app.update(look(Some(uuid::Uuid::new_v4()))));
    assert!(app.terminal_left_running(card).is_none());
    drop(app.update(look(worker)));
    assert!(matches!(
        app.terminal_footer_props(card, false, false),
        Some(crate::app::pane_retention::TerminalFooterProps::LeftRunning { .. })
    ));
    // What is left may be the program a launcher started.
    assert!(app.terminal_takes_input(card));

    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::Completed {
            exit_code,
            signal,
            intentional,
        }),
    );
    drop(app.update(look(worker)));
    assert!(app.ended_terminal(card).is_some());
    assert!(app.terminal_left_running(card).is_none());
}

/// The end of a program that failed is recorded before the terminal knows that
/// something it started still runs.
#[test]
fn a_failed_program_that_leaves_a_process_running_says_so_until_it_ends() {
    let (mut app, card, mut peer) = fixture();
    let left_running = |app: &Cagents| match app.terminal_footer_props(card, false, false) {
        Some(crate::app::pane_retention::TerminalFooterProps::Ended(footer)) => footer.left_running,
        _ => panic!("the footer says how the program ended"),
    };
    let end = |exited: bool| {
        let (exit_code, signal, intentional) = (3, None, false);
        Some(if exited {
            WireTerminalEvent::Exited {
                exit_code,
                signal,
                intentional,
            }
        } else {
            WireTerminalEvent::Completed {
                exit_code,
                signal,
                intentional,
            }
        })
    };
    apply(&mut app, card, &mut peer, end(true));
    assert!(!left_running(&app));
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::Error {
            operation: "wait for processes left running".into(),
            message: "Terminal process cleanup remains unconfirmed".into(),
        }),
    );
    assert!(left_running(&app));
    assert!(!app.terminal_takes_input(card));
    apply(&mut app, card, &mut peer, end(false));
    assert!(!left_running(&app));
}

/// `sleep 600 &`, a command that fails, then `exit`: the job has the terminal,
/// so nothing but its staying open says that anything is left.
#[test]
fn a_failed_program_whose_terminal_is_still_used_says_so_until_it_ends() {
    let (mut app, card, mut peer) = fixture();
    let left_running = |app: &Cagents| match app.terminal_footer_props(card, false, false) {
        Some(crate::app::pane_retention::TerminalFooterProps::Ended(footer)) => footer.left_running,
        _ => panic!("the footer says how the program ended"),
    };
    let (exit_code, signal, intentional) = (3, None, false);
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::Exited {
            exit_code,
            signal: signal.clone(),
            intentional,
        }),
    );
    let Some(CardRuntime::Terminal(handle)) = app.cards.get(&card) else {
        panic!("the terminal stays");
    };
    let worker = handle.execution_instance();
    assert!(!left_running(&app));
    drop(app.update(Message::TerminalProgramExited { card, worker }));
    assert!(left_running(&app));
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::Completed {
            exit_code,
            signal,
            intentional,
        }),
    );
    assert!(!left_running(&app));
    drop(app.update(Message::TerminalProgramExited { card, worker }));
    assert!(!left_running(&app));
}

#[test]
fn local_relaunch_retires_old_unread_without_acknowledging_it_or_same_session_reattach() {
    use crate::agent::{Activity, ActivityState, Provider};

    for ended in [false, true] {
        let (mut app, card, mut peer) = fixture();
        app.refresh_ui.focused = false;
        let CardKind::Terminal(original) = app.card_state(card).unwrap().kind.clone() else {
            panic!("terminal fixture");
        };
        // A separate card's unread attribution must survive the relaunch.
        let mut other = app.card_state(card).unwrap().clone();
        other.id = CardId::new();
        let unrelated = other.id;
        if let CardKind::Terminal(session) = &mut other.kind {
            session.id = TerminalId::new();
        }
        Arc::make_mut(&mut app.durable).cards.push(other);
        app.sidebar_state.observe_card_update(unrelated);
        let notice = uuid::Uuid::new_v4();
        let journal = |id, source| crate::notifications::Snapshot {
            diagnostic: None,
            notices: vec![crate::notifications::Notice {
                id,
                delivered: true,
                acknowledged: false,
                window: None,
                event: crate::notifications::Event {
                    content: None,
                    target: crate::notifications::Target::Session(source),
                    source_session: Some(source),
                    provider: Some(Provider::Claude),
                    directory: Some(original.launch.working_directory.clone()),
                    destination: None,
                    evidence: crate::notifications::Evidence {
                        key: "local-relaunch-unread".into(),
                        kind: crate::notifications::Kind::Succeeded,
                    },
                },
            }],
        };
        let old_journal = journal(notice, original.id);
        drop(app.update_notifications(notification_ui::Action::Snapshot(old_journal.clone())));
        let waiting = Activity::new(Provider::Claude, ActivityState::Waiting);
        apply(
            &mut app,
            card,
            &mut peer,
            Some(WireTerminalEvent::AgentActivityChanged {
                activity: Some(waiting),
            }),
        );
        assert_eq!(app.sidebar_state.card_activity(card), Some(waiting));
        assert!(app.sidebar_state.has_card_update(card));
        if ended {
            // Use the real framed event and normal App reducer, rather than
            // fabricating an ended descriptor around a still-running actor.
            apply(
                &mut app,
                card,
                &mut peer,
                Some(WireTerminalEvent::Completed {
                    exit_code: 0,
                    signal: None,
                    intentional: false,
                }),
            );
            assert!(app.ended_terminal(card).is_some());
            assert_eq!(app.sidebar_state.card_activity(card), None);
            assert!(app.sidebar_state.has_card_update(card));
        }
        let focused = app.workspace.focused();
        let durable_focused = app.durable.focused;
        // Dropping the returned task exercises the actual accepted relaunch
        // transition without executing any daemon/provider startup future.
        drop(app.update(Message::RetryCard(card)));
        let CardKind::Terminal(current) = app.card_state(card).unwrap().kind.clone() else {
            panic!("retry keeps the terminal pane");
        };
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
        assert!(matches!(*app.residency(card), Residency::Hydrating { .. }));
        assert_eq!(app.workspace.focused(), focused);
        assert_eq!(app.durable.focused, durable_focused);
        assert_eq!(current.launch, original.launch);
        assert!(app.sidebar_state.has_card_update(unrelated));
        assert!(!app.notification_ui.acknowledged_for_test(notice));
        assert!(!app.notification_ui.snapshot.notices[0].acknowledged);
        if !ended {
            assert_eq!(current.id, original.id, "same original actor reattachment");
            assert_eq!(app.sidebar_state.card_activity(card), Some(waiting));
            assert!(app.sidebar_state.has_card_update(card));
            continue;
        }
        assert_ne!(current.id, original.id);
        assert_eq!(current.predecessor, Some(original.id));
        assert_eq!(app.sidebar_state.card_activity(card), None);
        assert!(
            !app.sidebar_state.has_card_update(card),
            "old unread belongs to the old actor"
        );
        drop(app.update(Message::TerminalStarted {
            intent: TerminalStartIntent::Background,
            card,
            terminal: original.id,
            result: Err("late predecessor attachment".into()),
        }));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
        assert!(matches!(&app.card_state(card).unwrap().kind,
            CardKind::Terminal(session) if session.id == current.id));
        drop(app.update_notifications(notification_ui::Action::Snapshot(old_journal)));
        assert!(
            !app.sidebar_state.has_card_update(card),
            "late old journal cannot rebind"
        );
        assert!(!app.notification_ui.acknowledged_for_test(notice));
        let fresh = uuid::Uuid::new_v4();
        drop(
            app.update_notifications(notification_ui::Action::Snapshot(journal(
                fresh, current.id,
            ))),
        );
        assert!(
            app.sidebar_state.has_card_update(card),
            "new actor's unread remains usable"
        );
        drop(app.update(Message::TerminalStarted {
            intent: TerminalStartIntent::Background,
            card,
            terminal: current.id,
            result: Err("current relaunch unavailable".into()),
        }));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
        assert!(
            app.sidebar_state.has_card_update(card),
            "failure is not reading fresh news"
        );
        assert!(app.sidebar_state.has_card_update(unrelated));
        assert!(!app.notification_ui.acknowledged_for_test(fresh));
        assert_eq!(app.workspace.focused(), focused);
    }
}

#[test]
fn refused_key_before_completion_keeps_the_actual_app_surface_and_exit_status() {
    for refusal in [
        ProtocolError::terminal_input_worker_closed(),
        ProtocolError::terminal_output_completed(),
    ] {
        let (mut app, card, mut peer) = fixture();
        let proof = peer.handle.proof().unwrap();
        let continuity = terminal_continuity(app.card_state(card)).unwrap().clone();
        let uncertain = app.terminal_close_state.uncertain_proofs.clone();
        let recovery_attempts = app.terminal_recovery.recovery_attempts.clone();
        let mut observed = peer.observed.try_iter().collect::<Vec<_>>();
        *peer.reject_next_key.lock().unwrap() = Some(refusal);
        let key = crate::terminal::KeyInput {
            action: crate::terminal::KeyAction::Release,
            key: crate::terminal::TerminalKey::Enter,
            modifiers: crate::terminal::KeyModifiers::default(),
            text: None,
            unshifted_codepoint: None,
        };
        peer.handle.key(key.clone()).unwrap();
        loop {
            let request = peer.observed.recv_timeout(Duration::from_secs(3)).unwrap();
            let done = matches!(&request, ObservedInput::Key(actual) if *actual == key);
            observed.push(request);
            if done {
                break;
            }
        }
        let events = peer.handle.events();
        let deadline = Instant::now() + Duration::from_secs(3);
        while events.is_empty() {
            assert!(Instant::now() < deadline, "actual correlated key refusal");
            thread::sleep(Duration::from_millis(1));
        }
        // Force the refusal through App before any completion exists. A
        // generic Error here used to replace the retained terminal surface.
        let durable = Arc::clone(&app.durable);
        drop(app.update(Message::TerminalWake {
            card,
            generation: peer.handle.generation(),
        }));
        assert!(Arc::ptr_eq(&durable, &app.durable));
        assert!(
            matches!(app.cards.get(&card), Some(CardRuntime::Terminal(surface))
            if surface.terminal_id() == peer.handle.terminal_id() && surface.host_proof() == Some(proof.clone()))
        );
        assert_eq!(terminal_continuity(app.card_state(card)), Some(&continuity));
        assert!(
            app.ended_terminal(card).is_none(),
            "a refusal is not an exit receipt"
        );
        assert_eq!(app.terminal_recovery.recovery_attempts, recovery_attempts);
        assert_eq!(app.terminal_close_state.uncertain_proofs, uncertain);
        assert!(app.notices.entries.iter().any(|entry| {
            entry.notice.severity == NoticeSeverity::Warning
                && entry
                    .notice
                    .details
                    .as_deref()
                    .is_some_and(|details| details.contains("this input was not sent"))
        }));
        apply(
            &mut app,
            card,
            &mut peer,
            Some(WireTerminalEvent::Completed {
                exit_code: 23,
                signal: None,
                intentional: false,
            }),
        );
        assert!(matches!(
            &app.ended_terminal(card).unwrap().continuity,
            TerminalContinuity::RelaunchAvailable { last_exit: Some(exit), .. }
                if exit.code == Some(23) && exit.signal.is_none()
        ));
        assert!(
            matches!(app.cards.get(&card), Some(CardRuntime::Terminal(surface))
            if surface.terminal_id() == peer.handle.terminal_id() && surface.host_proof() == Some(proof.clone()))
        );
        assert_eq!(*app.residency(card), Residency::Hibernated);
        assert!(app.notices.entries.iter().any(|entry| {
            entry.notice.severity == NoticeSeverity::Error
                && entry
                    .notice
                    .message
                    .contains("exited with an error (status 23)")
        }));
        observed.extend(peer.observed.try_iter());
        assert_eq!(
            observed
                .iter()
                .filter(|r| matches!(r, ObservedInput::Connect))
                .count(),
            1
        );
        assert_eq!(
            observed
                .iter()
                .filter(|r| matches!(r, ObservedInput::Key(actual) if *actual == key))
                .count(),
            1,
            "no reconnect or automatic replay of the refused physical key"
        );
        assert!(!peer.worker.as_ref().unwrap().is_finished());
    }
}

/// How often it was said that typing may be lost with the connection.
fn told_of_lost_typing(app: &Cagents) -> usize {
    app.notices
        .recent()
        .filter(|entry| {
            entry
                .notice
                .message
                .contains("some of what you typed or pasted may not have arrived")
        })
        .count()
}

/// The terminal in front, whose connection has been lost for good and which
/// is being attached again.
fn lost_in_front() -> (Cagents, CardId, Peer) {
    let (mut app, card, mut peer) = fixture();
    // Or no terminal takes keys.
    app.refresh_ui.focused = true;
    assert_eq!(app.workspace.focused(), Some(card));
    assert!(app.pane_takes_keys(card, true));
    peer.lose(&mut app, card);
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    assert_eq!(told_of_lost_typing(&app), 0, "nothing was typed yet");
    (app, card, peer)
}

fn typing_pauses(app: &mut Cagents) {
    let paused = app.pause_typing();
    drop(app.update(paused));
}

fn press(app: &mut Cagents, key: super::tests::KeyPress) {
    drop(app.update(key.message(false)));
}

/// `card`'s terminal is attached again, by `intent`.
fn attached_again(app: &mut Cagents, card: CardId, intent: TerminalStartIntent) -> Peer {
    let CardKind::Terminal(session) = app.card_state(card).unwrap().kind.clone() else {
        panic!("a terminal card")
    };
    let proof = super::terminal_launch::terminal_continuity(app.card_state(card))
        .and_then(TerminalContinuity::live_proof)
        .expect("a live terminal");
    let peer = Peer::new(session.clone(), proof);
    let terminal = session.id;
    drop(app.terminal_started_for_operation(
        card,
        terminal,
        Ok(StartedTerminal {
            handle: peer.handle.clone().into(),
            session,
            spawned: false,
            save_failure: None,
        }),
        Some(intent),
    ));
    assert!(matches!(
        app.cards.get(&card),
        Some(CardRuntime::Terminal(_))
    ));
    peer
}

#[test]
fn typing_waits_for_a_terminal_that_is_attached_again() {
    use super::tests::KeyPress;
    use cosmic::iced::keyboard::key::Named;

    let (mut app, card, _lost) = lost_in_front();
    // However long it takes, what is typed meanwhile has nowhere to go.
    typing_pauses(&mut app);
    assert!(app.landed_on(card));
    press(&mut app, KeyPress::character("r"));
    assert_eq!(told_of_lost_typing(&app), 1);
    typing_pauses(&mut app);

    let _peer = attached_again(&mut app, card, TerminalStartIntent::Background);
    assert!(
        !app.pane_takes_keys(card, true),
        "what arrived of a command must not run by Enter alone"
    );
    press(&mut app, KeyPress::named(Named::Enter));
    typing_pauses(&mut app);
    assert!(app.pane_takes_keys(card, true), "a new command can");
}

/// Enter on Retry has the terminal attached; the next one must not run what
/// arrived of a command before.
#[test]
fn typing_pauses_for_a_terminal_the_person_had_attached_again() {
    let (mut app, card, _lost) = lost_in_front();
    drop(app.update(Message::Landing(keyboard_focus::LandingEvent::Pressed)));
    assert!(!app.landed_on(card));

    let _peer = attached_again(&mut app, card, TerminalStartIntent::Retry);
    assert!(!app.pane_takes_keys(card, true));
    typing_pauses(&mut app);
    assert!(app.pane_takes_keys(card, true));
}

/// Someone who paused as asked and types anew loses that too, and hears of it.
#[test]
fn typing_anew_for_a_terminal_still_away_is_told_again() {
    use super::tests::KeyPress;

    let (mut app, _, _lost) = lost_in_front();
    press(&mut app, KeyPress::character("l"));
    assert_eq!(told_of_lost_typing(&app), 1);
    app.notices.clear();
    press(&mut app, KeyPress::character("s"));
    assert_eq!(told_of_lost_typing(&app), 0, "part of what was told");
    typing_pauses(&mut app);
    press(&mut app, KeyPress::character("l"));
    assert_eq!(told_of_lost_typing(&app), 1);
}

/// A terminal can take long to come back, and its pane can be closed or left
/// from the keyboard meanwhile, though not by a key that was still typing.
#[test]
fn a_pane_whose_terminal_is_away_can_be_closed_and_left_after_a_pause() {
    use super::tests::KeyPress;
    use cosmic::iced::keyboard::{
        Modifiers,
        key::{Code, Named},
    };

    let (mut app, card, _lost) = lost_in_front();
    let keys = [
        KeyPress::character("w")
            .code(Code::KeyW)
            .modifiers(Modifiers::CTRL),
        KeyPress::named(Named::Tab),
        KeyPress::named(Named::Escape),
    ]
    .map(KeyPress::event);
    for key in &keys {
        assert!(app.typed_at_landing(card, key), "{key:?}");
    }
    typing_pauses(&mut app);
    for key in &keys {
        assert!(!app.typed_at_landing(card, key), "{key:?}");
    }
    let text = KeyPress::character("l").event();
    assert!(app.typed_at_landing(card, &text));
}

#[test]
fn a_paste_on_its_way_to_a_lost_terminal_is_told_as_not_sent() {
    let (mut app, card, mut peer) = fixture();
    drop(app.reserve_terminal_paste(card));
    assert!(app.has_terminal_transfer(card));
    peer.lose(&mut app, card);
    assert!(
        !app.has_terminal_transfer(card),
        "it goes with its terminal"
    );
    assert!(app.notices.recent().any(|entry| {
        entry
            .notice
            .message
            .contains("your paste or dropped file wasn't sent")
    }));
}

#[test]
fn worker_closed_wording_in_a_real_wire_error_remains_fatal() {
    let (mut app, card, mut peer) = fixture();
    apply(
        &mut app,
        card,
        &mut peer,
        Some(WireTerminalEvent::Error {
            operation: "send terminal key".into(),
            message: "the terminal worker has closed".into(),
        }),
    );
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Failed(_))));
    assert!(app.ended_terminal(card).is_none());
    assert!(app.notices.entries.iter().any(|entry| {
        entry.notice.severity == NoticeSeverity::Error
            && entry
                .notice
                .details
                .as_deref()
                .is_some_and(|details| details.contains("the terminal worker has closed"))
    }));
    assert!(
        !app.notices
            .entries
            .iter()
            .any(|entry| entry.notice.message.contains("couldn't take that input"))
    );
}

#[test]
fn passive_folder_loads_rebind_cached_attention_without_navigation_or_losing_explicit_filing() {
    use crate::{
        agent::{Activity, ActivityState, Provider},
        model::{BootId, HostIncarnation, HostSessionId, TerminalId},
    };

    fn passive_load(app: &mut Cagents, directory: &Path) -> ProjectId {
        let loaded = load_project(
            directory,
            None,
            CancellationToken::default(),
            true,
            Some(ProjectKind::Folder),
        )
        .unwrap();
        assert!(loaded.worktrees.is_empty());
        let project = loaded.project.id;
        app.repository_load.generations.insert(project, 1);
        drop(app.update(Message::RepositoryLoaded {
            open_cards: false,
            project_id: project,
            generation: 1,
            result: Ok(Box::new(loaded)),
        }));
        project
    }

    for explicitly_filed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let control = root.join("control");
        let parent = root.join("parent");
        let nested = parent.join("nested");
        for path in [&control, &nested] {
            std::fs::create_dir_all(path).unwrap();
        }
        let mut app = super::tests::context_inspector_test_app(true);
        let control_card = app.workspace.focused().unwrap();
        let CardKind::Terminal(control_session) =
            &mut app.card_state_mut(control_card).unwrap().kind
        else {
            panic!("original control pane is a terminal")
        };
        control_session.launch.working_directory = control.clone();
        let mut session = control_session.clone();
        drop(app.select_worktree(control.clone(), false));
        app.refresh_ui.focused = false;
        let original_focus = app.workspace.focused();
        let original_strip = app.workspace.order().collect::<Vec<_>>();
        FOLDER_ROOT_REFRESHES.set(0);

        let parent_id = passive_load(&mut app, &parent);
        let parent_key = app.sidebar_model.worktree_at(&parent).unwrap();
        assert_eq!(parent_key.project_id, parent_id);
        assert!(app.known_worktree_roots.contains(&parent));
        assert_eq!(FOLDER_ROOT_REFRESHES.get(), 1);
        assert_eq!(app.active_workspace.as_ref(), Some(&control));
        assert_eq!(app.workspace.focused(), original_focus);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), original_strip);

        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("passive-folder-test"),
            boot_id: BootId::new("passive-folder-test"),
            host_incarnation: HostIncarnation::new("passive-folder-test"),
        };
        session.id = TerminalId::new();
        session.launch.working_directory = nested.clone();
        session.continuity = TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        let terminal = session.id;
        let mut peer = Peer::new(session.clone(), proof.clone());
        let mut descriptor =
            TerminalDescriptor::relaunchable(terminal, session.launch.clone(), None);
        descriptor.session = session;
        drop(app.update(Message::HostedTerminalsObserved(vec![descriptor])));
        let adopted = app
            .durable
            .cards
            .iter()
            .filter(|entry| matches!(&entry.kind, CardKind::Terminal(session) if session.id == terminal))
            .map(|entry| entry.id)
            .collect::<Vec<_>>();
        assert_eq!(adopted.len(), 1);
        let card = adopted[0];
        assert!(!app.durable.card_scopes.contains_key(&card));
        assert_eq!(
            app.card_worktree(app.card_state(card).unwrap()),
            Some(parent.as_path())
        );
        app.cards
            .insert(card, CardRuntime::Terminal(peer.handle.clone().into()));
        if explicitly_filed {
            // An established user filing is durable authority, unlike the
            // derived owner cache that a new Folder boundary must invalidate.
            Arc::make_mut(&mut app.durable)
                .card_scopes
                .insert(card, parent.clone());
        }
        let working = Activity::new(Provider::Omp, ActivityState::Working);
        apply(
            &mut app,
            card,
            &mut peer,
            Some(WireTerminalEvent::AgentActivityChanged {
                activity: Some(working),
            }),
        );
        apply(&mut app, card, &mut peer, Some(WireTerminalEvent::Bell));
        assert_eq!(
            app.sidebar_state
                .agent_activity(parent_key.project_id, parent_key.worktree_id),
            Some(ActivityState::Working)
        );
        assert!(
            app.sidebar_state
                .has_agent_update(parent_key.project_id, parent_key.worktree_id)
        );
        let session_before = match &app.card_state(card).unwrap().kind {
            CardKind::Terminal(session) => session.clone(),
            _ => panic!(),
        };
        let generation = peer.handle.generation();

        let nested_id = passive_load(&mut app, &nested);
        let nested_key = app.sidebar_model.worktree_at(&nested).unwrap();
        assert_eq!(nested_key.project_id, nested_id);
        assert!(app.known_worktree_roots.contains(&nested));
        assert_eq!(FOLDER_ROOT_REFRESHES.get(), 2);
        assert_eq!(app.active_workspace.as_ref(), Some(&control));
        assert_eq!(app.workspace.focused(), original_focus);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), original_strip);
        assert_eq!(app.sidebar_state.card_activity(card), Some(working));
        assert!(app.sidebar_state.has_card_update(card));
        assert_eq!(peer.handle.terminal_id(), terminal);
        assert_eq!(peer.handle.proof(), Some(proof.clone()));
        assert_eq!(
            peer.handle.generation(),
            generation,
            "no fresh terminal event authorizes reattribution"
        );
        match &app.card_state(card).unwrap().kind {
            CardKind::Terminal(session) => assert_eq!(*session, session_before),
            _ => panic!(),
        }
        assert_eq!(app.durable.cards.iter().filter(|entry| matches!(&entry.kind, CardKind::Terminal(session) if session.id == terminal)).count(), 1);
        let owner = if explicitly_filed { &parent } else { &nested };
        let owner_key = if explicitly_filed {
            &parent_key
        } else {
            &nested_key
        };
        let other_key = if explicitly_filed {
            &nested_key
        } else {
            &parent_key
        };
        assert_eq!(
            app.card_worktree(app.card_state(card).unwrap()),
            Some(owner.as_path())
        );
        assert_eq!(
            app.sidebar_state
                .agent_activity(owner_key.project_id, owner_key.worktree_id),
            Some(ActivityState::Working)
        );
        assert!(
            app.sidebar_state
                .has_agent_update(owner_key.project_id, owner_key.worktree_id)
        );
        assert_eq!(
            app.sidebar_state
                .agent_activity(other_key.project_id, other_key.worktree_id),
            None
        );
        assert!(
            !app.sidebar_state
                .has_agent_update(other_key.project_id, other_key.worktree_id)
        );
        assert_eq!(
            app.durable.card_scopes.get(&card),
            explicitly_filed.then_some(&parent)
        );

        // Repeated passive loads/ordinary layout and output events do not
        // repeat canonicalization or rescan all original card owners.
        passive_load(&mut app, &nested);
        drop(app.resize_main_window(1200.0, 800.0));
        for _ in 0..4 {
            apply(&mut app, card, &mut peer, None);
        }
        assert_eq!(FOLDER_ROOT_REFRESHES.get(), 2);
        assert_eq!(app.sidebar_state.card_activity(card), Some(working));
        assert!(
            app.sidebar_state
                .has_agent_update(owner_key.project_id, owner_key.worktree_id)
        );
        let requests = peer.observed.try_iter().collect::<Vec<_>>();
        assert_eq!(
            requests
                .iter()
                .filter(|request| matches!(request, ObservedInput::Connect))
                .count(),
            1
        );
        assert!(
            requests
                .iter()
                .all(|request| matches!(request, ObservedInput::Connect)),
            "Folder adoption must not synthesize terminal input"
        );
    }
}
