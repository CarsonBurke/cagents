//! Orderings a redraw broadcast must keep now that its frames are encoded
//! outside the host lock. Each test plans a broadcast, lets something else
//! take the lock, then commits, and replays the subscriber's queue the way
//! `HostedTerminal` applies it.
use super::*;
use crate::{
    model::{BootId, HostIncarnation, HostSessionId},
    terminal::{CellSnapshot, CellText, RenderStreamFixture, RowSnapshot, ScrollSnapshot},
    terminal_ipc::{ServerResponse, SnapshotContent},
};

const ROWS: u16 = 3;

fn host() -> SharedHost {
    Arc::new(HostLock::new(HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("redraw-order"),
        boot_id: BootId::new("redraw-order-boot"),
        host_incarnation: HostIncarnation::new("redraw-order-incarnation"),
    })))
}

fn row(text: &str) -> Arc<RowSnapshot> {
    Arc::new(RowSnapshot {
        cells: text
            .split("")
            .filter(|cell| !cell.is_empty())
            .map(|cell| CellSnapshot {
                text: CellText::new(cell),
                ..CellSnapshot::default()
            })
            .collect(),
        ..RowSnapshot::default()
    })
}

fn grid(generation: u64, lines: &[Arc<RowSnapshot>]) -> RenderSnapshot {
    RenderSnapshot {
        generation,
        columns: 4,
        rows: lines.len() as u16,
        scroll: ScrollSnapshot {
            total: lines.len() as u64,
            len: lines.len() as u64,
            ..ScrollSnapshot::default()
        },
        lines: lines.to_vec().into(),
        ..RenderSnapshot::empty()
    }
}

fn text(snapshot: &RenderSnapshot) -> Vec<String> {
    snapshot
        .lines
        .iter()
        .map(|row| row.cells.iter().map(|cell| cell.text.as_str()).collect())
        .collect()
}

/// A terminal with one visible subscriber, which already drew and
/// acknowledged the frame of generation 1, delivered by a committed broadcast.
struct Fixture {
    shared: SharedHost,
    id: TerminalId,
    stream: RenderStreamFixture,
    delivery: Arc<DeliveryQueue>,
    lines: Vec<Arc<RowSnapshot>>,
    generation: u64,
}

impl Fixture {
    fn new() -> Self {
        let shared = host();
        let id = TerminalId::new();
        let stream = RenderStreamFixture::new(|_| {});
        let lines = vec![row("aaaa"), row("bbbb"), row("cccc")];
        stream.publish_snapshot(grid(1, &lines));
        let delivery = {
            let mut state = shared.lock().unwrap();
            let delivery = state.register_client(1);
            state.reserve_spawn(id).unwrap();
            state
                .finish_spawn(
                    1,
                    super::redraw_identity_tests::session(id),
                    stream.handle.clone(),
                    true,
                )
                .unwrap();
            delivery
        };
        let fixture = Self {
            shared,
            id,
            stream,
            delivery,
            lines,
            generation: 1,
        };
        broadcast_redraw(
            &Arc::downgrade(&fixture.shared),
            id,
            1,
            &fixture.stream.handle,
        );
        fixture.acknowledge(1, 1);
        fixture
    }

    /// Acknowledges `generation` for `client` as its connection does.
    fn acknowledge(&self, client: ClientId, generation: u64) {
        acknowledge_redraw(&self.shared, client, self.id, generation).unwrap();
    }

    /// The generation of the frame last recorded as sent to `client`.
    fn last_sent(&self, client: ClientId) -> u64 {
        self.shared
            .presentation()
            .lock()
            .subscriptions
            .last_sent(client, self.id)
            .unwrap()
            .generation
    }

    /// The subscriber draws and acknowledges every frame it was sent.
    fn acknowledge_sent(&self, client: ClientId) {
        self.acknowledge(client, self.last_sent(client));
    }

    /// Publishes the next grid, replacing one row so the delta is not empty.
    fn change(&mut self, index: usize, contents: &str) -> u64 {
        self.generation += 1;
        self.lines[index] = row(contents);
        self.stream
            .publish_snapshot(grid(self.generation, &self.lines));
        self.generation
    }

    fn plan(&self, generation: u64) -> Vec<PlannedFrame> {
        plan_redraw(
            &mut self.shared.lock().unwrap(),
            self.id,
            generation,
            &self.stream.handle,
            Recipients::Acknowledged,
        )
    }

    fn commit(&self, planned: Vec<PlannedFrame>) {
        let encoded = planned.into_iter().map(PlannedFrame::encode).collect();
        drop(commit_redraw(
            &mut self.shared.lock().unwrap(),
            self.id,
            &self.stream.handle,
            encoded,
        ));
    }

    fn acknowledged_source(&self) -> u64 {
        self.shared.presentation().lock().subscriptions.viewports[&(1, self.id)].acknowledged_source
    }

    /// Answers a `ClientRequest::Snapshot` as the daemon does: the reply is
    /// recorded under the lock, and its connection queues it afterwards.
    fn reply(&self, after: u64) -> Outbound {
        let snapshot = client_snapshot(&self.shared, 1, self.id, after).unwrap();
        let proof = self.shared.lock().unwrap().proof().clone();
        Outbound::response(
            &proof,
            7,
            crate::terminal_ipc::PreparedResponse::Decoded(ServerResponse::Snapshot {
                terminal_id: self.id,
                snapshot,
            }),
        )
    }

    /// Whether acknowledging what the subscriber shows releases the worker's
    /// capture credit, rather than leaving capture withheld.
    fn acknowledgement_releases_credit(&self, replay: &Replay) {
        if replay.pending_redraw.is_some() {
            return;
        }
        let shown = replay.screen.as_ref().unwrap().generation;
        let state = self.shared.lock().unwrap();
        let source = state.redraw_source(1, self.id, shown);
        assert_ne!(source, 0, "acknowledging frame {shown} releases nothing");
        assert_eq!(
            source,
            state.presentation.lock().subscriptions.viewports[&(1, self.id)].acknowledged_source
        );
    }
}

/// What the subscriber ends up with, replayed as `HostedTerminal` applies its
/// queue. Panics on a pushed frame that is not relative to exactly the frame
/// queued before it.
struct Replay {
    screen: Option<RenderSnapshot>,
    frames: Vec<u64>,
    /// How many pushed frames were row deltas.
    deltas: usize,
    /// A `Redraw` newer than the screen, which makes the client fetch.
    pending_redraw: Option<u64>,
    /// The client re-requested a full grid after a reply it could not apply.
    refetching: bool,
}

/// `snapshot_pending` is whether the client has a snapshot request in flight
/// when the queue starts; it then ignores `Redraw` and failed pushed frames.
fn replay(delivery: &DeliveryQueue, id: TerminalId, mut snapshot_pending: bool) -> Replay {
    delivery.close_after_drain();
    let mut replay = Replay {
        screen: None,
        frames: Vec::new(),
        deltas: 0,
        pending_redraw: None,
        refetching: false,
    };
    while let Some(message) = delivery.pop() {
        let reply = message.wire().request_id.is_some();
        let snapshot = match message.into_message() {
            ServerMessage::Snapshot {
                terminal_id,
                snapshot,
            } if terminal_id == id => Some(snapshot),
            ServerMessage::Response {
                response:
                    ServerResponse::Snapshot {
                        terminal_id,
                        snapshot,
                    },
            } if terminal_id == id => {
                snapshot_pending = false;
                snapshot
            }
            ServerMessage::Redraw {
                terminal_id,
                generation,
            } if terminal_id == id => {
                let cursor = replay.screen.as_ref().map_or(0, |screen| screen.generation);
                if generation > cursor && !snapshot_pending {
                    replay.pending_redraw = replay.pending_redraw.max(Some(generation));
                }
                None
            }
            _ => None,
        };
        let Some(snapshot) = snapshot else { continue };
        let current = replay.screen.as_ref();
        if let SnapshotContent::Delta {
            base_generation, ..
        } = &snapshot.content
            && !reply
        {
            replay.deltas += 1;
            assert_eq!(
                Some(*base_generation),
                current.map(|screen| screen.generation),
                "a delta was pushed against a frame other than the one queued before it"
            );
        }
        let Ok(resolved) = cagents_terminal_client::apply_snapshot(snapshot, current) else {
            // Only a reply can get here: its base was replaced by a frame
            // pushed before it. The client asks for a full grid.
            assert!(reply);
            replay.refetching = true;
            continue;
        };
        if let Some(current) = current
            && resolved.generation <= current.generation
        {
            // A hosted client drops a frame no newer than the one it holds.
            if !reply {
                assert_eq!(resolved.generation, current.generation);
                assert_eq!(
                    text(&resolved),
                    text(current),
                    "a pushed frame reused a number for a different screen"
                );
            }
            continue;
        }
        replay.frames.push(resolved.generation);
        replay.pending_redraw = replay
            .pending_redraw
            .filter(|redraw| *redraw > resolved.generation);
        replay.screen = Some(resolved);
    }
    replay
}

impl Replay {
    fn fetching(&self) -> bool {
        self.refetching || self.pending_redraw.is_some()
    }

    /// The subscriber either shows `expected` or is fetching the current
    /// screen.
    fn converges_to(&self, expected: &[Arc<RowSnapshot>]) {
        let screen = self
            .screen
            .as_ref()
            .expect("the subscriber received a frame");
        assert!(
            text(screen) == text(&grid(0, expected)) || self.fetching(),
            "the subscriber shows {:?} instead of {:?} and is not fetching",
            text(screen),
            text(&grid(0, expected))
        );
    }
}

#[test]
fn concurrent_broadcasts_never_queue_a_delta_against_a_frame_the_client_lacks() {
    // Two broadcasts for one terminal, from its worker thread and the shared
    // event notifier, in every order their two holds can interleave.
    let orders: [[(usize, bool); 4]; 6] = [
        [(0, false), (1, false), (0, true), (1, true)],
        [(0, false), (1, false), (1, true), (0, true)],
        [(1, false), (0, false), (0, true), (1, true)],
        [(1, false), (0, false), (1, true), (0, true)],
        [(0, false), (0, true), (1, false), (1, true)],
        [(1, false), (1, true), (0, false), (0, true)],
    ];
    for order in orders {
        let mut fixture = Fixture::new();
        let mut planned: [Option<Vec<PlannedFrame>>; 2] = [None, None];
        let mut changed = 0;
        for (broadcast, commit) in order {
            if commit {
                fixture.commit(planned[broadcast].take().unwrap());
            } else {
                changed += 1;
                let generation = fixture.change(changed, &format!("new{changed}"));
                planned[broadcast] = Some(fixture.plan(generation));
            }
        }
        // A broadcast that found the first frame unacknowledged skipped the
        // subscriber; drawing that frame brings the newest.
        fixture.acknowledge_sent(1);
        let replay = replay(&fixture.delivery, fixture.id, false);
        replay.converges_to(&fixture.lines);
        let last = *replay.frames.last().unwrap();
        assert_eq!(
            fixture
                .shared
                .presentation()
                .lock()
                .subscriptions
                .last_sent(1, fixture.id)
                .unwrap()
                .generation,
            last,
            "{order:?}: the recorded base is not the last frame queued"
        );
        fixture.acknowledgement_releases_credit(&replay);
    }
}

/// A wake can name an older generation than the capture it finds, when the
/// worker and the event notifier broadcast at once. The newer screen must get
/// a number of its own: under the old one the subscriber would drop it while
/// the daemon recorded it as the next delta's base.
#[test]
fn a_stale_wake_with_a_newer_capture_numbers_it_afresh() {
    let mut fixture = Fixture::new();
    let current = fixture.change(0, "two");
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        current,
        &fixture.stream.handle,
    );
    fixture.acknowledge_sent(1);
    let newest = fixture.change(1, "tres");
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        current,
        &fixture.stream.handle,
    );
    fixture.acknowledge_sent(1);
    // Its own wake then finds nothing it has not already sent.
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        newest,
        &fixture.stream.handle,
    );
    let last = fixture.change(2, "four");
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        last,
        &fixture.stream.handle,
    );
    let replay = replay(&fixture.delivery, fixture.id, false);
    assert_eq!(replay.frames.len(), 4, "{:?}", replay.frames);
    replay.converges_to(&fixture.lines);
    fixture.acknowledgement_releases_credit(&replay);
}

#[test]
fn a_sizeless_observer_does_not_own_an_unfocused_terminal() {
    use crate::terminal::TerminalSize;

    let fixture = Fixture::new();
    let mut state = fixture.shared.lock().unwrap();
    let id = fixture.id;
    // The phone's ordinary terminal attachment becomes visible without
    // sending Resize or Focus.
    state
        .set_visibility(1, id, TerminalVisibility::Visible)
        .unwrap();
    assert!(
        !state
            .presentation
            .lock()
            .subscriptions
            .size_owners
            .contains_key(&id)
    );

    state.register_client(2);
    state.attach(2, id).unwrap();
    state
        .set_visibility(2, id, TerminalVisibility::Visible)
        .unwrap();
    state
        .resize_client(
            2,
            id,
            TerminalSize {
                columns: 80,
                rows: 24,
                cell_width_px: 8,
                cell_height_px: 16,
            },
        )
        .unwrap();

    assert_eq!(
        state.presentation.lock().subscriptions.size_owners.get(&id),
        Some(&2)
    );
}

#[test]
fn a_frame_planned_before_a_resize_is_replaced_by_a_redraw() {
    let mut fixture = Fixture::new();
    let generation = fixture.change(0, "late");
    let planned = fixture.plan(generation);
    assert_eq!(planned.len(), 1);
    let resized = {
        let mut state = fixture.shared.lock().unwrap();
        state
            .resize_client(
                1,
                fixture.id,
                crate::terminal::TerminalSize {
                    columns: 4,
                    rows: ROWS + 2,
                    cell_width_px: 8,
                    cell_height_px: 16,
                },
            )
            .unwrap();
        state.presentation.lock().subscriptions.viewports[&(1, fixture.id)].revision
    };
    let before = fixture.acknowledged_source();
    fixture.commit(planned);
    assert_eq!(
        fixture.acknowledged_source(),
        before,
        "an unsent frame must not move the acknowledged capture"
    );
    let replay = replay(&fixture.delivery, fixture.id, false);
    assert_eq!(
        replay.frames,
        [1],
        "no frame at the old size after a resize"
    );
    assert_eq!(replay.pending_redraw, Some(resized));
}

#[test]
fn a_frame_planned_for_a_recreated_viewport_is_replaced_by_a_redraw() {
    let mut fixture = Fixture::new();
    let id = fixture.id;
    // Start with no recorded base, so a base mismatch cannot detect reattachment.
    {
        let mut state = fixture.shared.lock().unwrap();
        state.detach(1, id).unwrap();
        state.attach(1, id).unwrap();
        state
            .set_visibility(1, id, TerminalVisibility::Visible)
            .unwrap();
    }
    let generation = fixture.change(0, "late");
    let planned = fixture.plan(generation);
    assert_eq!(planned.len(), 1);
    {
        let mut state = fixture.shared.lock().unwrap();
        state.detach(1, id).unwrap();
        state.attach(1, id).unwrap();
        state
            .resize_client(
                1,
                id,
                crate::terminal::TerminalSize {
                    columns: 4,
                    rows: ROWS + 2,
                    cell_width_px: 8,
                    cell_height_px: 16,
                },
            )
            .unwrap();
        state
            .set_visibility(1, id, TerminalVisibility::Visible)
            .unwrap();
        let pres = state.presentation.lock();
        let view = &pres.subscriptions.viewports[&(1, id)];
        assert_eq!(view.revision, planned[0].revision);
    }

    fixture.commit(planned);
    assert_eq!(fixture.acknowledged_source(), 0);
    let replay = replay(&fixture.delivery, fixture.id, false);
    assert_eq!(replay.frames, [1]);
    assert_eq!(replay.pending_redraw, Some(generation));
}

/// A `ClientRequest::Snapshot` reply is recorded under the lock but queued by
/// its connection after the lock is released. A redraw in between must not
/// queue ahead of it a frame based on the reply, which the client lacks. The
/// reply is the subscriber's unacknowledged frame, so the redraw skips it;
/// drawing the reply brings the current screen as a delta against it.
#[test]
fn a_redraw_racing_a_snapshot_reply_waits_for_the_reply_to_be_drawn() {
    let mut fixture = Fixture::new();
    fixture.change(0, "reply");
    let reply = fixture.reply(1);
    let generation = fixture.change(1, "push");
    let queued = fixture.delivery.queued();
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        generation,
        &fixture.stream.handle,
    );
    assert_eq!(
        fixture.delivery.queued(),
        queued,
        "a frame overtook the reply"
    );
    fixture.delivery.push(reply).unwrap();
    fixture.acknowledge_sent(1);
    let replay = replay(&fixture.delivery, fixture.id, true);
    assert!(!replay.refetching);
    assert_eq!(replay.deltas, 1, "the owed frame was not a delta");
    assert_eq!(
        text(replay.screen.as_ref().unwrap()),
        text(&grid(0, &fixture.lines))
    );
    fixture.acknowledgement_releases_credit(&replay);
}

/// A hibernated view gives its grid up, and on reveal fetches a full one,
/// which the daemon numbers as the screen the subscriber already acknowledged
/// when nothing changed meanwhile. That earlier acknowledgement does not mean
/// it holds the reply: a redraw queued ahead of the reply must be a full
/// frame, or the client could apply neither and, its acknowledgement
/// watermark unchanged, never acknowledge again.
#[test]
fn a_redraw_ahead_of_a_reveal_reply_numbered_as_acknowledged_is_full() {
    let mut fixture = Fixture::new();
    for visibility in [TerminalVisibility::Hibernated, TerminalVisibility::Visible] {
        fixture
            .shared
            .lock()
            .unwrap()
            .set_visibility(1, fixture.id, visibility)
            .unwrap();
    }
    // What the hibernated view received before; it holds no grid now.
    while fixture.delivery.queued() > 0 {
        drop(fixture.delivery.pop());
    }
    let reply = fixture.reply(0);
    assert_eq!(fixture.last_sent(1), 1, "the reply was numbered afresh");
    let generation = fixture.change(0, "late");
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        generation,
        &fixture.stream.handle,
    );
    fixture.delivery.push(reply).unwrap();
    let replay = replay(&fixture.delivery, fixture.id, true);
    assert_eq!(replay.deltas, 0);
    assert_eq!(
        text(replay.screen.as_ref().unwrap()),
        text(&grid(0, &fixture.lines))
    );
    fixture.acknowledgement_releases_credit(&replay);
}

/// A terminal's last screen before an exit retires surfaces reaches even a
/// subscriber still drawing its previous frame: once its surface retires it
/// acknowledges nothing more, so it would never be sent.
#[test]
fn the_final_redraw_reaches_a_subscriber_with_a_frame_in_flight() {
    let mut fixture = Fixture::new();
    let first = fixture.change(0, "busy");
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        first,
        &fixture.stream.handle,
    );
    let last = fixture.change(1, "done");
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        last,
        &fixture.stream.handle,
    );
    assert_eq!(
        fixture.last_sent(1),
        first,
        "an unacknowledged frame was followed"
    );
    broadcast_redraw_to(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        last,
        &fixture.stream.handle,
        Recipients::Final,
    );
    let replay = replay(&fixture.delivery, fixture.id, false);
    assert_eq!(replay.frames.len(), 3, "{:?}", replay.frames);
    assert_eq!(
        text(replay.screen.as_ref().unwrap()),
        text(&grid(0, &fixture.lines))
    );
}

#[test]
fn a_frame_encoded_for_a_retired_worker_never_reaches_a_same_id_successor() {
    let mut fixture = Fixture::new();
    let generation = fixture.change(0, "old");
    let planned = fixture.plan(generation);
    assert_eq!(planned.len(), 1);
    let successor = RenderStreamFixture::new(|_| {});
    successor.publish_snapshot(grid(1, &[row("next"), row("next"), row("next")]));
    {
        let mut state = fixture.shared.lock().unwrap();
        drop(state.retire_terminal(fixture.id).unwrap());
        state.reserve_spawn(fixture.id).unwrap();
        state
            .finish_spawn(
                1,
                super::redraw_identity_tests::session(fixture.id),
                successor.handle.clone(),
                true,
            )
            .unwrap();
    }
    // The successor presents its own first frame before the old commit runs.
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        1,
        &successor.handle,
    );
    let successor_frame = Arc::clone(
        fixture
            .shared
            .presentation()
            .lock()
            .subscriptions
            .last_sent(1, fixture.id)
            .unwrap(),
    );
    let commands = successor.queued_commands();
    fixture.commit(planned);
    assert_eq!(successor.queued_commands(), commands);
    let proof = {
        let state = fixture.shared.lock().unwrap();
        assert!(Arc::ptr_eq(
            state
                .presentation
                .lock()
                .subscriptions
                .last_sent(1, fixture.id)
                .unwrap(),
            &successor_frame
        ));
        state.proof_handle()
    };
    // Mark the end of the queue: nothing may follow the successor's frame.
    let marker = TerminalId::new();
    fixture
        .delivery
        .push(Outbound::broadcast(
            &proof,
            ServerMessage::Redraw {
                terminal_id: marker,
                generation: 0,
            },
        ))
        .unwrap();
    fixture.delivery.close_after_drain();
    let mut after_successor = None;
    while let Some(message) = fixture.delivery.pop() {
        match message.into_message() {
            ServerMessage::Snapshot { terminal_id, .. } if terminal_id == fixture.id => {
                after_successor = Some(Vec::new());
            }
            other => {
                if let Some(after) = after_successor.as_mut() {
                    after.push(other);
                }
            }
        }
    }
    assert!(
        matches!(
            after_successor.expect("the successor's frame was queued").as_slice(),
            [ServerMessage::Redraw { terminal_id, .. }] if *terminal_id == marker
        ),
        "the retired worker's commit queued a message after the successor's frame"
    );
}

#[test]
fn a_subscriber_hidden_after_planning_gets_nothing_and_its_reveal_returns_credit() {
    let mut fixture = Fixture::new();
    let generation = fixture.change(0, "late");
    let planned = fixture.plan(generation);
    let before = fixture.acknowledged_source();
    fixture
        .shared
        .lock()
        .unwrap()
        .set_visibility(1, fixture.id, TerminalVisibility::Hidden)
        .unwrap();
    fixture.commit(planned);
    assert_eq!(fixture.acknowledged_source(), before);
    // The reveal notifies; the client answers by fetching what it missed.
    fixture
        .shared
        .lock()
        .unwrap()
        .set_visibility(1, fixture.id, TerminalVisibility::Visible)
        .unwrap();
    let reply = fixture.reply(1);
    fixture.delivery.push(reply).unwrap();
    let replay = replay(&fixture.delivery, fixture.id, false);
    assert_eq!(replay.frames.len(), 2, "the hidden frame was pushed");
    replay.converges_to(&fixture.lines);
    assert_eq!(fixture.acknowledged_source(), generation);
    assert!(!replay.fetching());
    fixture.acknowledgement_releases_credit(&replay);
}

/// How the worker of a terminal still being spawned comes to be hidden.
#[derive(Clone, Copy, Debug)]
enum HiddenWhileStarting {
    /// A wake finds only the spawning client, attached hidden for now.
    ByWake,
    /// Another client attaches, shows the terminal, then hides it.
    ByAnotherClient,
}

/// Fills the worker's bounded command queue, as a worker busy with a flood of
/// input would leave it.
fn fill_commands(stream: &RenderStreamFixture) {
    let refused = std::iter::repeat_with(|| stream.handle.scroll_to_bottom()).find_map(Result::err);
    assert_eq!(refused, Some(TerminalSendError::Full));
}

/// A spawning client is attached hidden until its spawn is published. Its
/// worker may be hidden meanwhile, so publishing it visible must reveal the
/// worker, or it captures nothing more until the terminal exits. The
/// publication has committed by then, so the reveal must not be refusable by
/// a full command queue either.
#[test]
fn publishing_a_spawn_reveals_a_worker_hidden_while_it_started() {
    for (hidden_by, initially_visible, queue_full) in [
        (HiddenWhileStarting::ByWake, true, false),
        (HiddenWhileStarting::ByAnotherClient, true, false),
        (HiddenWhileStarting::ByWake, false, false),
        (HiddenWhileStarting::ByWake, true, true),
        (HiddenWhileStarting::ByAnotherClient, true, true),
    ] {
        let shared = host();
        let id = TerminalId::new();
        let stream = RenderStreamFixture::new(|_| {});
        stream.publish(1);
        {
            let mut state = shared.lock().unwrap();
            state.register_client(1);
            state.register_client(2);
            state
                .install_startup_parent(
                    Some(1),
                    super::redraw_identity_tests::session(id),
                    stream.handle.clone(),
                    false,
                    None,
                    None,
                    None,
                )
                .unwrap();
            state.publication_pending.insert(
                id,
                PendingPublication {
                    #[cfg(target_os = "linux")]
                    deferred_workspace: false,
                    handle: stream.handle.clone(),
                    source: super::redraw_identity_tests::session(id),
                    pane: None,
                    original: PublicationSource::Observed(None),
                    reservation: None,
                },
            );
        }
        match hidden_by {
            HiddenWhileStarting::ByWake => {
                broadcast_redraw(&Arc::downgrade(&shared), id, 1, &stream.handle);
            }
            HiddenWhileStarting::ByAnotherClient => {
                let mut state = shared.lock().unwrap();
                state.attach(2, id).unwrap();
                state
                    .set_visibility(2, id, TerminalVisibility::Visible)
                    .unwrap();
                state
                    .set_visibility(2, id, TerminalVisibility::Hidden)
                    .unwrap();
            }
        }
        assert_eq!(stream.drain_visibility(), Some(false), "{hidden_by:?}");
        if queue_full {
            fill_commands(&stream);
        }

        let options = TerminalSpawnOptions {
            initially_visible,
            ..TerminalSpawnOptions::default()
        };
        publish_installed_terminal(&shared, Some(1), id, &stream.handle, &options).unwrap();
        assert_eq!(
            stream.drain_visibility(),
            initially_visible.then_some(true),
            "{hidden_by:?}, initially visible: {initially_visible}, queue full: {queue_full}"
        );
    }
}

/// Visibility requests are levels, not queued commands: a full command queue
/// refuses none of them, and the newest replaces a redraw's Hide.
#[test]
fn a_full_command_queue_refuses_no_visibility_change() {
    use TerminalVisibility::{Hibernated, Hidden, Visible};
    let fixture = Fixture::new();
    let set = |visibility| {
        fixture
            .shared
            .lock()
            .unwrap()
            .set_visibility(1, fixture.id, visibility)
    };
    set(Hidden).unwrap();
    // The worker published before it applied the hide; the redraw re-asks.
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        1,
        &fixture.stream.handle,
    );
    assert_eq!(fixture.stream.take_host_visibility(), Some(Hidden));
    // Every request below is made while the queue stays full.
    fill_commands(&fixture.stream);
    set(Visible).unwrap();
    assert_eq!(fixture.stream.take_host_visibility(), Some(Visible));
    set(Hibernated).unwrap();
    assert_eq!(fixture.stream.take_host_visibility(), Some(Hibernated));
    let mut state = fixture.shared.lock().unwrap();
    state.register_client(2);
    state.attach(2, fixture.id).unwrap();
    assert_eq!(
        fixture.stream.take_host_visibility(),
        Some(Hidden),
        "attach"
    );
    state.detach(2, fixture.id).unwrap();
    assert_eq!(
        fixture.stream.take_host_visibility(),
        Some(Hibernated),
        "detach"
    );
    drop(state);
    fill_commands(&fixture.stream);
}

/// A worker reveals once per transition to Visible: each reveal forces a
/// full capture and resets the subscriber's capture credit. A client leaving
/// while another still shows the terminal changes nothing.
#[test]
fn a_client_leaving_a_terminal_another_shows_does_not_reveal_it_again() {
    use TerminalVisibility::{Hidden, Visible};
    let fixture = Fixture::new();
    // Whatever installing the terminal asked of its worker.
    fixture.stream.take_host_visibility();
    let mut state = fixture.shared.lock().unwrap();
    state.register_client(2);
    state.attach(2, fixture.id).unwrap();
    state.set_visibility(2, fixture.id, Visible).unwrap();
    assert_eq!(fixture.stream.take_host_visibility(), None);
    drop(state.unregister_client(2));
    assert_eq!(
        fixture.stream.take_host_visibility(),
        None,
        "the remaining viewer's terminal was revealed again"
    );
    // Control: the last viewer leaving does change it.
    drop(state.unregister_client(1));
    assert_eq!(fixture.stream.take_host_visibility(), Some(Hidden));
}

/// A redraw pushes its frames under the host lock. When that overflows a slow
/// client's queue, what the queue discards, frames included, must be freed by
/// the client's writer, not inside the broadcast's hold.
#[test]
fn a_redraw_overflowing_a_slow_client_frees_nothing_under_the_host_lock() {
    let mut fixture = Fixture::new();
    let proof = fixture.shared.lock().unwrap().proof_handle();
    while fixture.delivery.queued() < DEFAULT_CLIENT_QUEUE_CAPACITY {
        fixture
            .delivery
            .push(Outbound::broadcast(
                &proof,
                ServerMessage::TerminalObserved {
                    terminal_id: TerminalId::new(),
                    epoch: 0,
                },
            ))
            .unwrap();
    }
    let queued = Arc::strong_count(&proof);
    let generation = fixture.change(0, "over");
    broadcast_redraw(
        &Arc::downgrade(&fixture.shared),
        fixture.id,
        generation,
        &fixture.stream.handle,
    );
    // The refused frame and the QueueFull notice joined the discarded queue.
    assert_eq!(Arc::strong_count(&proof), queued + 2);
    let next = fixture.change(1, "gone");
    assert!(
        fixture.plan(next).is_empty(),
        "a frame was built for a closed connection"
    );
    let notice = fixture.delivery.pop().unwrap();
    assert!(matches!(
        notice.wire().message,
        ServerMessage::Error(error) if error.code == ProtocolErrorCode::QueueFull
    ));
    drop(notice);
    assert!(fixture.delivery.pop().is_none());
    assert_eq!(
        Arc::strong_count(&proof),
        queued - DEFAULT_CLIENT_QUEUE_CAPACITY
    );
}

/// Redraw credit is shared: the worker captures again as soon as any
/// subscriber acknowledges. A subscriber that acknowledges nothing meanwhile,
/// like a device window behind a slow ssh link beside the phone, must not be
/// pushed every capture the fast one paces. Snapshots cannot be coalesced, so
/// its queue would overflow and the daemon would disconnect it (QueueFull),
/// leaving its pane reconnecting in a loop.
#[test]
fn a_slow_subscriber_beside_a_fast_one_holds_one_unacknowledged_frame() {
    const CAPTURES: usize = 1_000;
    let mut fixture = Fixture::new();
    let id = fixture.id;
    let slow = {
        let mut state = fixture.shared.lock().unwrap();
        let slow = state.register_client(2);
        state.attach(2, id).unwrap();
        state
            .set_visibility(2, id, TerminalVisibility::Visible)
            .unwrap();
        slow
    };
    // What the fast subscriber already drew.
    while fixture.delivery.queued() > 0 {
        drop(fixture.delivery.pop());
    }
    let mut fast_frames = 0;
    for capture in 0..CAPTURES {
        let generation = fixture.change(capture % usize::from(ROWS), &format!("{capture:04}"));
        broadcast_redraw(
            &Arc::downgrade(&fixture.shared),
            id,
            generation,
            &fixture.stream.handle,
        );
        // The fast subscriber drains its socket and draws every frame.
        while fixture.delivery.queued() > 0 {
            let message = fixture.delivery.pop().unwrap();
            fast_frames += usize::from(matches!(
                message.into_message(),
                ServerMessage::Snapshot { .. }
            ));
        }
        fixture.acknowledge_sent(1);
    }
    assert_eq!(fast_frames, CAPTURES, "the fast subscriber was held back");
    assert!(
        !slow.is_closed(),
        "the slow subscriber was disconnected with {} messages queued",
        slow.queued()
    );
    assert!(
        slow.queued() <= 2,
        "the slow subscriber holds {} undelivered messages",
        slow.queued()
    );
    // Drawing the one frame it holds brings it the current screen, as a delta
    // against that frame.
    fixture.acknowledge_sent(2);
    let replay = replay(&slow, id, false);
    assert_eq!(replay.frames.len(), 2, "{:?}", replay.frames);
    assert_eq!(replay.deltas, 1, "the owed frame was not a delta");
    assert_eq!(
        text(replay.screen.as_ref().unwrap()),
        text(&grid(0, &fixture.lines))
    );
    assert!(!replay.fetching());
}

/// A connection that closes between the holds refuses the frame. It is
/// neither recorded as sent nor freed under the commit's hold.
#[test]
fn a_frame_for_a_connection_closed_after_planning_is_refused() {
    let mut fixture = Fixture::new();
    let generation = fixture.change(0, "late");
    let planned = fixture.plan(generation);
    assert_eq!(planned.len(), 1);
    let recorded = |fixture: &Fixture| {
        Arc::clone(
            fixture
                .shared
                .presentation()
                .lock()
                .subscriptions
                .last_sent(1, fixture.id)
                .unwrap(),
        )
    };
    let sent = recorded(&fixture);
    let before = fixture.acknowledged_source();
    fixture.delivery.close_after_drain();
    fixture.commit(planned);
    assert!(
        Arc::ptr_eq(&recorded(&fixture), &sent),
        "a refused frame was recorded as sent"
    );
    assert_eq!(fixture.acknowledged_source(), before);
}

/// The same property with real threads: two broadcasts race for every
/// pair of generations the worker publishes, one with the newer generation
/// and one with the older, as the worker and the shared event notifier can.
/// The deterministic interleavings above are what cover each order; this
/// checks nothing else is missed when the holds actually contend.
#[test]
fn racing_broadcast_threads_keep_every_delta_chained() {
    const STEPS: usize = 100;
    let mut fixture = Fixture::new();
    let host = Arc::downgrade(&fixture.shared);
    let id = fixture.id;
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let wakes = Arc::new(std::sync::Mutex::new([0_u64; 2]));
    let racers = (0..2)
        .map(|racer| {
            let host = host.clone();
            let worker = fixture.stream.handle.clone();
            let barrier = Arc::clone(&barrier);
            let wakes = Arc::clone(&wakes);
            thread::spawn(move || {
                for _ in 0..STEPS {
                    barrier.wait();
                    let generation = wakes.lock().unwrap()[racer];
                    broadcast_redraw(&host, id, generation, &worker);
                    barrier.wait();
                }
            })
        })
        .collect::<Vec<_>>();
    for step in 0..STEPS {
        let older = fixture.change(step % usize::from(ROWS), &format!("{step:03}a"));
        let newer = fixture.change((step + 1) % usize::from(ROWS), &format!("{step:03}b"));
        *wakes.lock().unwrap() = [older, newer];
        barrier.wait();
        barrier.wait();
        // The subscriber draws what it was sent before the next capture.
        fixture.acknowledge_sent(1);
    }
    for racer in racers {
        racer.join().unwrap();
    }
    let replay = replay(&fixture.delivery, fixture.id, false);
    replay.converges_to(&fixture.lines);
    fixture.acknowledgement_releases_credit(&replay);
    assert!(
        replay.frames.len() > STEPS / 2,
        "the racing broadcasts delivered {} of {STEPS} frames",
        replay.frames.len()
    );
}

/// A daemon that restarted keeps no watermark for a terminal, so a client
/// that reattaches with no grid is numbered from the bottom again, while it
/// still holds the high acknowledgement mark of its attachment to the old
/// daemon and acknowledges only above it. That mark, which it acknowledges
/// first on its new connection, sets the floor: the screen it is owed, and a
/// snapshot it asks for with nothing new to show, are numbered above it and
/// full, so it applies them, acknowledges them, and keeps receiving frames.
#[test]
fn a_reattach_with_no_grid_is_numbered_above_the_clients_old_mark() {
    let fixture = Fixture::new();
    let old_mark = 500;
    let (delivery, id) = {
        let mut state = fixture.shared.lock().unwrap();
        let delivery = state.register_client(2);
        state.attach(2, fixture.id).unwrap();
        state.resume_presentation(2, fixture.id, 0);
        state
            .set_visibility(2, fixture.id, TerminalVisibility::Visible)
            .unwrap();
        (delivery, fixture.id)
    };
    while delivery.queued() > 0 {
        drop(delivery.pop());
    }

    // What `HostedTerminal` sends first on its new connection.
    acknowledge_redraw(&fixture.shared, 2, id, old_mark).unwrap();
    let reply = client_snapshot(&fixture.shared, 2, id, 0)
        .unwrap()
        .expect("a screen");
    assert!(
        reply.generation > old_mark,
        "the reply {} is not above the client's mark",
        reply.generation
    );

    let owed = replay(&delivery, id, false);
    assert!(!owed.frames.is_empty(), "the owed screen was not sent");
    assert!(
        owed.frames.iter().all(|frame| *frame > old_mark),
        "{:?}",
        owed.frames
    );
    assert_eq!(owed.deltas, 0, "the owed screen was a delta");

    // It draws that screen: an acknowledgement of what it was sent ends the
    // floor, and one above what was published is refused again.
    acknowledge_redraw(&fixture.shared, 2, id, reply.generation).unwrap();
    assert_eq!(
        acknowledge_redraw(&fixture.shared, 2, id, reply.generation + 1000)
            .err()
            .unwrap()
            .code,
        ProtocolErrorCode::InvalidRequest
    );
}

/// A client whose UI had not drawn its newest frame when the daemon went
/// away holds a generation above its acknowledgement mark, and drops frames
/// below it. Drawing it later acknowledges that generation, which raises the
/// floor again rather than being refused.
#[test]
fn a_floor_rises_to_a_frame_the_client_drew_late() {
    let fixture = Fixture::new();
    let (mark, held) = (500, 520);
    let (delivery, id) = {
        let mut state = fixture.shared.lock().unwrap();
        let delivery = state.register_client(2);
        state.attach(2, fixture.id).unwrap();
        state.resume_presentation(2, fixture.id, 0);
        state
            .set_visibility(2, fixture.id, TerminalVisibility::Visible)
            .unwrap();
        (delivery, fixture.id)
    };
    while delivery.queued() > 0 {
        drop(delivery.pop());
    }
    acknowledge_redraw(&fixture.shared, 2, id, mark).unwrap();
    acknowledge_redraw(&fixture.shared, 2, id, held).unwrap();
    let reply = client_snapshot(&fixture.shared, 2, id, 0)
        .unwrap()
        .expect("a screen");
    assert!(
        reply.generation > held,
        "{} is not above {held}",
        reply.generation
    );
    let owed = replay(&delivery, id, false);
    assert!(
        owed.frames.last().is_some_and(|frame| *frame > held),
        "{:?}",
        owed.frames
    );
    assert_eq!(owed.deltas, 0, "an owed screen was a delta");
}

/// Another subscriber on the new daemon already numbers its frames above
/// this client's old mark, so its view starts above that mark too, but below
/// a frame the client holds and drops anything under. Acknowledging the old
/// mark covers nothing this daemon sent it, so it does not end the floor:
/// acknowledging the frame it holds raises the floor above it.
#[test]
fn a_floor_outlasts_a_mark_that_another_subscriber_numbered_past() {
    let fixture = Fixture::new();
    let (mark, held) = (500, 700);
    let (delivery, id) = {
        let mut state = fixture.shared.lock().unwrap();
        state
            .presentation
            .lock()
            .subscriptions
            .viewports
            .get_mut(&(1, fixture.id))
            .unwrap()
            .revision = 600;
        let delivery = state.register_client(2);
        state.attach(2, fixture.id).unwrap();
        state.resume_presentation(2, fixture.id, 0);
        state
            .set_visibility(2, fixture.id, TerminalVisibility::Visible)
            .unwrap();
        assert!(
            state.presentation.lock().subscriptions.viewports[&(2, fixture.id)].revision > mark
        );
        (delivery, fixture.id)
    };
    while delivery.queued() > 0 {
        drop(delivery.pop());
    }
    acknowledge_redraw(&fixture.shared, 2, id, mark).unwrap();
    acknowledge_redraw(&fixture.shared, 2, id, held).unwrap();
    let reply = client_snapshot(&fixture.shared, 2, id, 0)
        .unwrap()
        .expect("a screen");
    assert!(
        reply.generation > held,
        "{} is not above {held}",
        reply.generation
    );
    let owed = replay(&delivery, id, false);
    assert!(
        owed.frames.last().is_some_and(|frame| *frame > held),
        "{:?}",
        owed.frames
    );
    assert_eq!(owed.deltas, 0, "the owed screen was a delta");
}

#[test]
fn adopted_completed_terminal_writes_last_exit_to_sqlite_panes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let shared = host();
    {
        let mut state = shared.lock().unwrap();
        state.install_model(
            super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        );
        state.register_client(1);
    }
    let id = TerminalId::new();
    let launch = crate::model::LaunchRecipe::shell(root.clone()).unwrap();
    let session = crate::model::TerminalSession {
        id,
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    };
    let pane = crate::workspace_model::views::Pane {
        id: crate::model::CardId::new(),
        title: "Adopted completed".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: crate::model::CardKind::Terminal(session.clone()),
    };
    let scope = crate::workspace_model::views::Scope::Worktree {
        repository: root.clone(),
        path: root.clone(),
    };
    {
        let writer = super::super::workspace::writer(&shared).unwrap();
        let mut registry = writer.lock().unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: root.clone(),
                name: "repo".into(),
                kind: Default::default(),
            })
            .unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::SeedView {
                scope,
                panes: vec![pane],
                closed: Vec::new(),
            })
            .unwrap();
    }

    let stream = RenderStreamFixture::new(|_| {});
    stream.mark_adopted();
    stream.complete_with(crate::terminal::TerminalEvent::Completed {
        exit_code: 12,
        signal: None,
        intentional: false,
    });
    {
        let mut state = shared.lock().unwrap();
        state
            .install_startup_parent(
                None,
                session.clone(),
                stream.handle.clone(),
                false,
                None,
                None,
                None,
            )
            .unwrap();
        state.publication_pending.insert(
            id,
            PendingPublication {
                #[cfg(target_os = "linux")]
                deferred_workspace: false,
                handle: stream.handle.clone(),
                source: session,
                pane: None,
                original: PublicationSource::Observed(None),
                reservation: None,
            },
        );
    }
    let options = TerminalSpawnOptions::default();
    let published = publish_installed_terminal(&shared, None, id, &stream.handle, &options)
        .unwrap()
        .resolve_transcript();
    assert!(matches!(
        &published.session.continuity,
        crate::model::TerminalContinuity::RelaunchAvailable {
            last_exit: Some(exit),
            ..
        } if exit.code == Some(12)
    ));
    let writer = super::super::workspace::writer(&shared).unwrap();
    let model = writer.lock().unwrap().model().unwrap();
    assert!(matches!(
        &model.views[0].panes[0].kind,
        crate::model::CardKind::Terminal(saved)
            if matches!(
                &saved.continuity,
                crate::model::TerminalContinuity::RelaunchAvailable {
                    last_exit: Some(exit),
                    ..
                } if exit.code == Some(12)
            )
    ));
}

#[test]
fn adopted_terminal_preserves_resume_hint_while_fresh_spawn_resets() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let shared = host();
    {
        let mut state = shared.lock().unwrap();
        state.install_model(
            super::super::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        );
        state.register_client(1);
    }
    let scope = crate::workspace_model::views::Scope::Worktree {
        repository: root.clone(),
        path: root.clone(),
    };
    let launch = crate::model::LaunchRecipe::shell(root.clone()).unwrap();
    let id_3a = TerminalId::new();
    let id_3b = TerminalId::new();
    let mut session_3a = crate::model::TerminalSession {
        id: id_3a,
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: Some("claude --resume from-recovery-source".into()),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch.clone(),
            last_exit: None,
        },
    };
    let session_3b_saved = crate::model::TerminalSession {
        id: id_3b,
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: Some("codex resume saved-in-sqlite".into()),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: launch.clone(),
            last_exit: None,
        },
    };
    {
        let writer = super::super::workspace::writer(&shared).unwrap();
        let mut registry = writer.lock().unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::OpenProject {
                repository: root.clone(),
                name: "repo".into(),
                kind: Default::default(),
            })
            .unwrap();
        registry
            .apply(&crate::workspace_model::ModelEdit::SeedView {
                scope,
                panes: vec![
                    crate::workspace_model::views::Pane {
                        id: crate::model::CardId::new(),
                        title: "3A".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        scope: None,
                        kind: crate::model::CardKind::Terminal(session_3a.clone()),
                    },
                    crate::workspace_model::views::Pane {
                        id: crate::model::CardId::new(),
                        title: "3B".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        scope: None,
                        kind: crate::model::CardKind::Terminal(session_3b_saved.clone()),
                    },
                ],
                closed: Vec::new(),
            })
            .unwrap();
    }

    // Path 3A: Adopted worker preserves Recovery.source.resume_hint through
    // install_startup_parent and publish_installed_terminal.
    let stream_3a = RenderStreamFixture::new(|_| {});
    stream_3a.mark_adopted();
    {
        let mut state = shared.lock().unwrap();
        state
            .install_startup_parent(
                None,
                session_3a.clone(),
                stream_3a.handle.clone(),
                false,
                None,
                None,
                None,
            )
            .unwrap();
        state.publication_pending.insert(
            id_3a,
            PendingPublication {
                #[cfg(target_os = "linux")]
                deferred_workspace: false,
                handle: stream_3a.handle.clone(),
                source: session_3a.clone(),
                pane: None,
                original: PublicationSource::Observed(None),
                reservation: None,
            },
        );
    }
    let desc_3a = publish_installed_terminal(
        &shared,
        None,
        id_3a,
        &stream_3a.handle,
        &TerminalSpawnOptions::default(),
    )
    .unwrap()
    .resolve_transcript();
    assert_eq!(
        desc_3a.session.resume_hint.as_deref(),
        Some("claude --resume from-recovery-source")
    );

    // Path 3B: Adopted worker whose holder had resume_hint: None restores the
    // saved SQLite resume_hint during publish_installed_terminal.
    let mut session_3b_holder_none = session_3b_saved.clone();
    session_3b_holder_none.resume_hint = None;
    let stream_3b = RenderStreamFixture::new(|_| {});
    stream_3b.mark_adopted();
    {
        let mut state = shared.lock().unwrap();
        state
            .install_startup_parent(
                None,
                session_3b_holder_none.clone(),
                stream_3b.handle.clone(),
                false,
                None,
                None,
                None,
            )
            .unwrap();
        state.publication_pending.insert(
            id_3b,
            PendingPublication {
                #[cfg(target_os = "linux")]
                deferred_workspace: false,
                handle: stream_3b.handle.clone(),
                source: session_3b_holder_none,
                pane: None,
                original: PublicationSource::Observed(None),
                reservation: None,
            },
        );
    }
    let desc_3b = publish_installed_terminal(
        &shared,
        None,
        id_3b,
        &stream_3b.handle,
        &TerminalSpawnOptions::default(),
    )
    .unwrap()
    .resolve_transcript();
    assert_eq!(
        desc_3b.session.resume_hint.as_deref(),
        Some("codex resume saved-in-sqlite")
    );
    assert_eq!(
        shared
            .lock()
            .unwrap()
            .terminals
            .get(&id_3b)
            .unwrap()
            .session
            .resume_hint
            .as_deref(),
        Some("codex resume saved-in-sqlite")
    );

    // Negative control: fresh spawn (not adopted) still resets resume_hint to
    // observed_hint_from_launch.
    session_3a.id = TerminalId::new();
    session_3a.resume_hint = Some("stale-hint-must-reset".into());
    let fresh = RenderStreamFixture::new(|_| {});
    {
        let mut state = shared.lock().unwrap();
        state
            .install_startup_parent(
                None,
                session_3a.clone(),
                fresh.handle.clone(),
                false,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            state
                .terminals
                .get(&session_3a.id)
                .unwrap()
                .session
                .resume_hint,
            crate::model::agent_recovery::observed_hint_from_launch(&session_3a.launch)
        );
    }
}
