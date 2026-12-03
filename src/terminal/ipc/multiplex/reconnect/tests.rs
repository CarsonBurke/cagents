use std::{collections::VecDeque, num::NonZeroU32};

use tokio::{io::AsyncReadExt, sync::oneshot, task::JoinHandle};

use crate::model::{BootId, HostIncarnation, HostSessionId};

use super::{super::driver::LaneEvent, *};

const CONTROL: StreamId = NonZeroU32::new(1).unwrap();
const BULK: StreamId = NonZeroU32::new(2).unwrap();
const STREAMS: [(StreamId, Traffic); 2] = [(CONTROL, Traffic::Control), (BULK, Traffic::Bulk)];
const DEADLINE: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(10);

fn proof(incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("fixture-daemon"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

struct Peer {
    lanes: BTreeMap<StreamId, Lane>,
    driver: JoinHandle<Result<(), DriverError>>,
}

impl Peer {
    fn admitted_pair(proof: HostSessionProof) -> (Admitted, Self) {
        // Both sides are fixture-owned and enter the driver with streams
        // already admitted. This never trusts proof text sent by a peer.
        let (socket, peer) = UnixStream::pair().unwrap();
        let (driver, lanes) = Driver::new(peer, ReceiveBudget::default(), STREAMS).unwrap();
        (
            Admitted {
                socket,
                proof,
                streams: STREAMS.to_vec(),
            },
            Self {
                lanes,
                driver: tokio::spawn(driver.run()),
            },
        )
    }

    async fn cut(self) {
        self.driver.abort();
        assert!(self.driver.await.unwrap_err().is_cancelled());
    }
}

async fn receives(lane: &mut Lane, bytes: &[u8]) {
    let Some(LaneEvent::Data(chunk)) = lane.receive().await else {
        panic!("the admitted lane did not receive the fixture message");
    };
    assert_eq!(chunk.bytes(), bytes);
}

async fn wait_state(state: &mut watch::Receiver<Status>, expected: Status) {
    assert_eq!(
        *state.wait_for(|value| *value == expected).await.unwrap(),
        expected
    );
}

#[tokio::test]
async fn waiters_share_retries_and_bind_once_without_replaying_an_old_request() {
    timeout(DEADLINE, async {
        let pin = proof("initial");
        let (initial, mut old_peer) = Peer::admitted_pair(pin.clone());
        let (bound, mut epochs) = mpsc::channel(1);
        let (status, mut state) = watch::channel(Status::Starting);
        let (dialled, mut attempts) = mpsc::channel(4);
        let (unavailable, first) = oneshot::channel();
        let (admit, second) = oneshot::channel();
        let mut replies = VecDeque::from([first, second]);
        let supervisor = tokio::spawn(run(
            initial,
            DEADLINE,
            RETRY,
            move |expected| {
                let reply = replies.pop_front().expect("only two dials");
                let dialled = dialled.clone();
                async move {
                    dialled.send(expected).await.unwrap();
                    reply.await.unwrap()
                }
            },
            bound,
            status,
        ));

        let mut initial = epochs.recv().await.unwrap();
        assert_eq!(initial.epoch, 0);
        wait_state(&mut state, Status::Ready(0)).await;
        let prior = initial.lanes.remove(&CONTROL).unwrap();
        prior.queue(b"previous request").await.unwrap();
        receives(
            old_peer.lanes.get_mut(&CONTROL).unwrap(),
            b"previous request",
        )
        .await;

        let (waiting, mut waiters) = mpsc::channel(3);
        let mut clients = Vec::new();
        for _ in 0..3 {
            let mut client = state.clone();
            let waiting = waiting.clone();
            clients.push(tokio::spawn(async move {
                wait_state(&mut client, Status::Reconnecting(0)).await;
                waiting.send(()).await.unwrap();
                wait_state(&mut client, Status::Ready(1)).await;
                assert!(!client.has_changed().unwrap());
            }));
        }
        let dropped_client = state.clone();
        old_peer.cut().await;
        assert_eq!(attempts.recv().await.unwrap(), pin);
        for _ in 0..3 {
            waiters.recv().await.unwrap();
        }
        assert!(matches!(
            attempts.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        drop(dropped_client);

        assert!(unavailable.send(Err(DialFailure::Unavailable)).is_ok());
        assert_eq!(attempts.recv().await.unwrap(), pin);
        assert!(matches!(
            attempts.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(*state.borrow(), Status::Reconnecting(0));

        let (replacement, mut peer) = Peer::admitted_pair(pin);
        assert!(admit.send(Ok(replacement)).is_ok());
        let rebound = epochs.recv().await.unwrap();
        assert_eq!(rebound.epoch, 1);
        for client in clients {
            client.await.unwrap();
        }
        wait_state(&mut state, Status::Ready(1)).await;
        assert!(!state.has_changed().unwrap());
        assert!(matches!(
            epochs.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            attempts.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(prior.queue(b"stale lane").await.is_err());

        // The owner explicitly issues new work on the new connection. The
        // prior request reached the old peer, but had no reply to relay.
        rebound.lanes[&CONTROL]
            .queue(b"fresh request")
            .await
            .unwrap();
        receives(peer.lanes.get_mut(&CONTROL).unwrap(), b"fresh request").await;
        drop(rebound);
        supervisor.await.unwrap().unwrap();
        assert!(matches!(
            peer.driver.await.unwrap(),
            Err(DriverError::Disconnected)
        ));
    })
    .await
    .expect("waiters stalled the reconnect or duplicated a binding");
}

#[tokio::test]
async fn a_different_incarnation_is_rejected_before_starting_the_driver() {
    timeout(DEADLINE, async {
        let (initial, peer) = Peer::admitted_pair(proof("initial"));
        let (socket, mut foreign_peer) = UnixStream::pair().unwrap();
        let mut replacement = Some(Admitted {
            socket,
            proof: proof("replacement"),
            streams: STREAMS.to_vec(),
        });
        let (bound, mut epochs) = mpsc::channel(1);
        let (status, mut state) = watch::channel(Status::Starting);
        let supervisor = tokio::spawn(run(
            initial,
            DEADLINE,
            RETRY,
            async move |expected: &HostSessionProof| {
                assert_eq!(expected, &proof("initial"));
                Ok(replacement
                    .take()
                    .expect("no retry after the proof changed"))
            },
            bound,
            status,
        ));
        let _initial = epochs.recv().await.unwrap();
        wait_state(&mut state, Status::Ready(0)).await;
        peer.cut().await;
        wait_state(&mut state, Status::Rejected).await;
        assert!(matches!(supervisor.await.unwrap(), Err(Error::Rejected)));
        assert!(epochs.recv().await.is_none());
        assert_eq!(foreign_peer.read(&mut [0; 1]).await.unwrap(), 0);
    })
    .await
    .expect("a different daemon was admitted or retried");
}

#[tokio::test]
async fn cancelling_every_waiter_closes_the_in_progress_reconnect_socket() {
    timeout(DEADLINE, async {
        let (initial, peer) = Peer::admitted_pair(proof("initial"));
        let (socket, mut unanswered_peer) = UnixStream::pair().unwrap();
        let mut pending = Some(socket);
        let (bound, mut epochs) = mpsc::channel(1);
        let (status, mut state) = watch::channel(Status::Starting);
        let (dialled, mut attempts) = mpsc::channel(1);
        let supervisor = tokio::spawn(run(
            initial,
            DEADLINE,
            RETRY,
            move |expected| {
                let mut socket = pending.take().expect("only one active attempt");
                let dialled = dialled.clone();
                async move {
                    dialled.send(expected).await.unwrap();
                    // Dropping an unanswered admission read closes its socket.
                    let _ = socket.read(&mut [0; 1]).await;
                    Err(DialFailure::Rejected)
                }
            },
            bound,
            status,
        ));
        let _initial = epochs.recv().await.unwrap();
        wait_state(&mut state, Status::Ready(0)).await;
        let mut other = state.clone();
        peer.cut().await;
        wait_state(&mut state, Status::Reconnecting(0)).await;
        wait_state(&mut other, Status::Reconnecting(0)).await;
        assert_eq!(attempts.recv().await.unwrap(), proof("initial"));

        drop(state);
        assert!(!supervisor.is_finished());
        assert!(!other.has_changed().unwrap());
        drop(other);
        supervisor.await.unwrap().unwrap();
        assert!(epochs.recv().await.is_none());
        assert_eq!(unanswered_peer.read(&mut [0; 1]).await.unwrap(), 0);
        assert!(attempts.recv().await.is_none());
    })
    .await
    .expect("cancelling disconnected waiters leaked the dial or rebound");
}
