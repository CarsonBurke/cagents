use std::{collections::BTreeMap, num::NonZeroU32, path::PathBuf, time::Duration};

use tokio::{net::UnixStream, sync::oneshot, task::JoinHandle, time::timeout};

use super::*;
use crate::{
    model::{BootId, HostIncarnation, HostSessionId},
    terminal::ipc::{
        PROTOCOL_VERSION, ProtocolErrorCode,
        multiplex::{
            BULK_WINDOW, ReceiveBudget, StreamId,
            driver::{Driver, DriverError},
        },
    },
};

const CONTROL: StreamId = NonZeroU32::new(1).unwrap();
const BULK: StreamId = NonZeroU32::new(2).unwrap();
const DEADLINE: Duration = Duration::from_secs(15);

fn proof(incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

struct Endpoint {
    carrier: Carrier,
    lanes: BTreeMap<StreamId, Lane>,
    driver: JoinHandle<Result<(), DriverError>>,
}

impl Endpoint {
    fn start(socket: UnixStream, pinned: HostSessionProof) -> Self {
        let (driver, lanes) = Driver::new(
            socket,
            ReceiveBudget::default(),
            [(CONTROL, Traffic::Control), (BULK, Traffic::Bulk)],
        )
        .unwrap();
        let carrier = Carrier::bind(
            &lanes[&CONTROL],
            PROTOCOL_VERSION,
            pinned,
            BufferBudget::default(),
        )
        .unwrap();
        Self {
            carrier,
            lanes,
            driver: tokio::spawn(driver.run()),
        }
    }
}

fn endpoints() -> (Endpoint, Endpoint) {
    let (left, right) = UnixStream::pair().unwrap();
    (
        Endpoint::start(left, proof("daemon")),
        Endpoint::start(right, proof("daemon")),
    )
}

#[tokio::test]
async fn an_independent_status_reply_completes_while_inventory_is_pending() {
    timeout(DEADLINE, async {
        let (mut client, mut host) = endpoints();
        let status = client.lanes.remove(&CONTROL).unwrap();
        let inventory = client.lanes.remove(&BULK).unwrap();
        let status_reply = host.lanes.remove(&CONTROL).unwrap();
        let inventory_reply = host.lanes.remove(&BULK).unwrap();
        let (inventory_read, wait_inventory) = oneshot::channel();
        let (status_read, wait_status) = oneshot::channel();
        // Keep the aggregate inventory above one mux window, with separate
        // ordinary paths as the daemon returns for resident transcripts.
        let transcripts: Vec<_> = (0..3_000)
            .map(|number| PathBuf::from(format!(
                "/fixture/projects/workspace-{number}/cagents/transcripts/299ce02b-db20-493e-ae2e-cf36dcf35862/{number}.jsonl"
            )))
            .collect();
        assert!(
            transcripts.iter().map(|path| path.as_os_str().len()).sum::<usize>()
                > BULK_WINDOW as usize
        );
        let request_id = NonZeroU64::new(7).unwrap();

        let fetch_inventory = async {
            let actual = client.carrier.call(inventory, request_id, ClientRequest::ListResidentTerminals).await.unwrap();
            let ServerResponse::ResidentTerminals { terminals, transcripts: actual } = actual else {
                panic!("expected resident terminal inventory");
            };
            assert!(terminals.is_empty());
            assert_eq!(actual, transcripts);
        };
        let serve_inventory = async {
            let request = host.carrier.accept(inventory_reply).await.unwrap();
            assert_eq!(request.request(), &ClientRequest::ListResidentTerminals);
            inventory_read.send(()).unwrap();
            wait_status.await.unwrap();
            request.reply(Ok(ServerResponse::ResidentTerminals {
                terminals: Vec::new(),
                transcripts: transcripts.clone(),
            })).await.unwrap();
        };
        let fetch_status = async {
            wait_inventory.await.unwrap();
            let response = client.carrier.call(status, request_id, ClientRequest::BuildInfo).await.unwrap();
            assert_eq!(response, ServerResponse::BuildInfo { version: "fixture".into() });
            status_read.send(()).unwrap();
        };
        let serve_status = async {
            let request = host.carrier.accept(status_reply).await.unwrap();
            assert_eq!(request.request(), &ClientRequest::BuildInfo);
            request.reply(Ok(ServerResponse::BuildInfo { version: "fixture".into() })).await.unwrap();
        };
        tokio::join!(fetch_inventory, serve_inventory, fetch_status, serve_status);
        assert_eq!(client.carrier.budget.0.load(Ordering::Relaxed), 0);
        assert_eq!(host.carrier.budget.0.load(Ordering::Relaxed), 0);
        let _ = client.driver.await;
        let _ = host.driver.await;
    })
    .await
    .expect("inventory or independent status traffic stalled");
}

#[tokio::test]
async fn physical_loss_after_accept_leaves_the_call_interrupted() {
    timeout(DEADLINE, async {
        let (mut client, mut peer) = endpoints();
        let outgoing = client.lanes.remove(&CONTROL).unwrap();
        let incoming = peer.lanes.remove(&CONTROL).unwrap();
        let call = client.carrier.call(
            outgoing,
            NonZeroU64::new(3).unwrap(),
            ClientRequest::BuildInfo,
        );
        let fail = async {
            let accepted = peer.carrier.accept(incoming).await.unwrap();
            assert_eq!(accepted.request(), &ClientRequest::BuildInfo);
            let Incoming { mut lane, .. } = accepted;
            let mut partial = vec![0; lane.traffic().max_chunk_bytes()];
            partial[..LENGTH_PREFIX_BYTES]
                .copy_from_slice(&(CONTROL_FRAME_BYTES as u32).to_be_bytes());
            lane.queue(&partial).await.unwrap();
            // This second chunk requires the receiver to have copied the
            // first and returned its credit. Leave the envelope incomplete.
            lane.queue_wait(b"continuation", &Arc::new(Notify::new()))
                .await
                .unwrap();
            assert_eq!(
                client.carrier.budget.0.load(Ordering::Relaxed),
                CONTROL_FRAME_BYTES
            );
            peer.driver.abort();
            assert!(peer.driver.await.unwrap_err().is_cancelled());
        };
        let (result, ()) = tokio::join!(call, fail);
        assert!(matches!(result, Err(CarrierError::Interrupted)));
        assert_eq!(client.carrier.budget.0.load(Ordering::Relaxed), 0);
    })
    .await
    .expect("a lost reply kept the old call running");
}

#[tokio::test]
async fn reply_identity_and_stream_epoch_are_checked_independently() {
    timeout(DEADLINE, async {
        let (mut client, mut peer) = endpoints();
        let (mut other, _other_peer) = endpoints();
        assert!(matches!(
            client
                .carrier
                .call(
                    other.lanes.remove(&CONTROL).unwrap(),
                    NonZeroU64::new(7).unwrap(),
                    ClientRequest::BuildInfo
                )
                .await,
            Err(CarrierError::DifferentConnection)
        ));
        let request_id = NonZeroU64::new(7).unwrap();
        for (id, reply_id, incarnation) in [
            (CONTROL, request_id.get() + 1, "daemon"),
            (BULK, request_id.get(), "replacement"),
        ] {
            let outgoing = client.lanes.remove(&id).unwrap();
            let incoming = peer.lanes.remove(&id).unwrap();
            let call = client
                .carrier
                .call(outgoing, request_id, ClientRequest::BuildInfo);
            let wrong_reply = async {
                let Incoming { mut lane, .. } = peer.carrier.accept(incoming).await.unwrap();
                peer.carrier
                    .send(
                        &mut lane,
                        MAX_FRAME_BYTES,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(reply_id),
                            proof: proof(incarnation),
                            message: ServerMessage::Response {
                                response: ServerResponse::BuildInfo {
                                    version: "wrong reply".into(),
                                },
                            },
                        },
                    )
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::join!(call, wrong_reply);
            assert!(matches!(result, Err(CarrierError::InvalidEnvelope)));
        }
    })
    .await
    .expect("the reply identity check did not settle");
}

#[tokio::test]
async fn a_split_prefix_checks_capacity_before_reading_the_body() {
    timeout(DEADLINE, async {
        let (mut client, mut peer) = endpoints();
        let sending = client.lanes.remove(&CONTROL).unwrap();
        let receiving = peer.lanes.remove(&CONTROL).unwrap();
        let prefix = ((CONTROL_FRAME_BYTES + 1) as u32).to_be_bytes();
        let send_prefix = async {
            sending.queue(&prefix[..2]).await.unwrap();
            // The receiving side cannot qualify the length until it has read
            // the rest of the prefix. Leave the lane open after those bytes.
            sending.queue(&prefix[2..]).await.unwrap();
        };
        let ((), result) = tokio::join!(send_prefix, peer.carrier.accept(receiving));
        assert!(matches!(
            result,
            Err(CarrierError::Frame(FrameError::InvalidLength { .. }))
        ));
        assert_eq!(peer.carrier.budget.0.load(Ordering::Relaxed), 0);
    })
    .await
    .expect("oversized frame waited for a body");
}

#[tokio::test]
async fn a_correlated_refusal_keeps_its_protocol_error() {
    timeout(DEADLINE, async {
        let (mut client, mut peer) = endpoints();
        let outgoing = client.lanes.remove(&CONTROL).unwrap();
        let incoming = peer.lanes.remove(&CONTROL).unwrap();
        let refusal = ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "fixture refusal",
            false,
        );
        let call = client.carrier.call(
            outgoing,
            NonZeroU64::new(5).unwrap(),
            ClientRequest::BuildInfo,
        );
        let reply = async {
            peer.carrier
                .accept(incoming)
                .await
                .unwrap()
                .reply(Err(refusal.clone()))
                .await
                .unwrap();
        };
        let (result, ()) = tokio::join!(call, reply);
        assert!(matches!(result, Err(CarrierError::Refused(error)) if error == refusal));
    })
    .await
    .expect("protocol refusal did not settle");
}

#[test]
fn bulk_buffers_leave_capacity_for_control() {
    let budget = BufferBudget::default();
    let bulk_cap = MAX_BUFFER_BYTES - CONTROL_BUFFER_RESERVE;
    let held = budget.reserve(bulk_cap, Traffic::Bulk).unwrap();
    assert!(matches!(
        budget.reserve(1, Traffic::Bulk),
        Err(CarrierError::BufferLimit)
    ));
    let control = budget
        .reserve(CONTROL_BUFFER_RESERVE, Traffic::Control)
        .unwrap();
    assert!(matches!(
        budget.reserve(1, Traffic::Control),
        Err(CarrierError::BufferLimit)
    ));
    drop(held);
    let replacement = budget
        .reserve(bulk_cap - CONTROL_BUFFER_RESERVE, Traffic::Bulk)
        .unwrap();
    drop((replacement, control));
    assert_eq!(budget.0.load(Ordering::Relaxed), 0);
}
