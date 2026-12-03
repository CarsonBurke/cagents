use std::{num::NonZeroU32, os::fd::AsRawFd, sync::atomic::Ordering, time::Duration};

use tokio::{task::JoinHandle, time::timeout};

use super::*;
use crate::terminal::ipc::multiplex::BULK_WINDOW;

const TEST_DEADLINE: Duration = Duration::from_secs(15);
const CONTROL: StreamId = NonZeroU32::new(1).unwrap();
const BULK: StreamId = NonZeroU32::new(2).unwrap();
const LANES: [(StreamId, Traffic); 2] = [(CONTROL, Traffic::Control), (BULK, Traffic::Bulk)];

struct Endpoint {
    control: Lane,
    bulk: Lane,
    task: JoinHandle<Result<(), DriverError>>,
}

impl Endpoint {
    fn open(socket: UnixStream) -> Self {
        let (driver, mut lanes) = Driver::new(socket, ReceiveBudget::default(), LANES).unwrap();
        Self {
            control: lanes.remove(&CONTROL).unwrap(),
            bulk: lanes.remove(&BULK).unwrap(),
            task: tokio::spawn(driver.run()),
        }
    }
}

async fn read_chunk(lane: &mut Lane, expected: &[u8]) -> LaneChunk {
    let Some(LaneEvent::Data(chunk)) = lane.receive().await else {
        panic!("expected data on this lane");
    };
    assert_eq!(chunk.bytes(), expected);
    chunk
}

fn fill_commands(lane: &Lane) -> Vec<oneshot::Receiver<Result<(), FlowError>>> {
    let results = (0..PENDING_COMMANDS)
        .map(|_| {
            let (completed, result) = oneshot::channel();
            assert!(
                lane.commands
                    .try_send(Command {
                        id: lane.id,
                        operation: Operation::Queue {
                            bytes: vec![1],
                            wake: None
                        },
                        completed,
                    })
                    .is_ok()
            );
            result
        })
        .collect();
    assert_eq!(lane.commands.capacity(), 0);
    results
}

async fn close(left: Endpoint, right: Endpoint) {
    let Endpoint {
        control,
        bulk,
        task,
    } = left;
    drop((control, bulk));
    assert!(task.await.unwrap().is_ok());
    assert!(matches!(
        right.task.await.unwrap(),
        Err(DriverError::Disconnected)
    ));
}

#[tokio::test]
async fn a_paused_lane_and_its_cancellation_leave_control_responsive() {
    timeout(TEST_DEADLINE, async {
        let (left_socket, right_socket) = UnixStream::pair().unwrap();
        let mut left = Endpoint::open(left_socket);
        let mut right = Endpoint::open(right_socket);
        let page = vec![3; BULK_WINDOW as usize / 4 - CHUNK_OVERHEAD];
        for _ in 0..4 {
            left.bulk.queue(&page).await.unwrap();
        }
        assert!(matches!(
            left.bulk.queue(&page).await,
            Err(LaneError::Flow(FlowError::WouldBlock))
        ));

        // The bulk mailbox has received no reads or returned credits.
        left.control.queue(b"status").await.unwrap();
        drop(read_chunk(&mut right.control, b"status").await);

        let Endpoint {
            control: mut left_control,
            bulk,
            task,
        } = left;
        bulk.cancel().await.unwrap();
        loop {
            match right.bulk.receive().await {
                Some(LaneEvent::Data(chunk)) => assert_eq!(chunk.bytes(), page),
                Some(LaneEvent::Cancelled) => break,
                _ => panic!("expected the paused lane to be cancelled"),
            }
        }
        assert!(right.bulk.receive().await.is_none());

        right.control.queue(b"still connected").await.unwrap();
        drop(read_chunk(&mut left_control, b"still connected").await);

        // The local Drop path has already sent its one notice. Retiring a
        // lane after an observed peer cancel succeeds as well.
        right.bulk.cancel().await.unwrap();

        drop(left_control);
        assert!(task.await.unwrap().is_ok());
        assert!(matches!(
            right.task.await.unwrap(),
            Err(DriverError::Disconnected)
        ));
    })
    .await
    .expect("the bulk lane delayed control or cancellation");
}

#[tokio::test]
async fn an_idle_lane_drop_cancels_even_when_the_command_queue_is_full() {
    timeout(TEST_DEADLINE, async {
        let (left_socket, right_socket) = UnixStream::pair().unwrap();
        let budget = ReceiveBudget::default();
        let (driver, mut lanes) = Driver::new(left_socket, budget.clone(), LANES).unwrap();
        let bulk = lanes.remove(&BULK).unwrap();
        let mut control = lanes.remove(&CONTROL).unwrap();
        let queued = fill_commands(&bulk);
        drop(bulk);
        let left_task = tokio::spawn(driver.run());
        let mut right = Endpoint::open(right_socket);

        // The peer never sent anything on the dropped lane. Its first
        // event is Cancel, even with a full queue of older sends locally.
        assert!(matches!(
            right.bulk.receive().await,
            Some(LaneEvent::Cancelled)
        ));
        for result in queued {
            assert!(matches!(
                result.await.unwrap(),
                Err(FlowError::StreamClosed | FlowError::UnknownStream)
            ));
        }
        assert_eq!(
            budget.0.load(Ordering::Relaxed),
            Traffic::Control.window() as usize
        );

        control.queue(b"status").await.unwrap();
        drop(read_chunk(&mut right.control, b"status").await);
        right.control.queue(b"acknowledged").await.unwrap();
        drop(read_chunk(&mut control, b"acknowledged").await);
        drop(control);
        assert!(left_task.await.unwrap().is_ok());
        assert!(matches!(
            right.task.await.unwrap(),
            Err(DriverError::Disconnected)
        ));
    })
    .await
    .expect("cancellation waited for peer data or blocked a sibling");
}

#[tokio::test]
async fn a_cancelled_consumer_returns_credit_with_a_full_command_queue() {
    timeout(TEST_DEADLINE, async {
        let (socket, _peer) = UnixStream::pair().unwrap();
        let (mut driver, mut lanes) = Driver::new(socket, ReceiveBudget::default(), LANES).unwrap();
        let mut bulk = lanes.remove(&BULK).unwrap();
        let _queued = fill_commands(&bulk);
        let input = driver
            .flow
            .receive(Frame::Data {
                stream: BULK,
                bytes: vec![3],
            })
            .unwrap();
        driver.deliver(input, &mut Outbound::default()).unwrap();
        let received = read_chunk(&mut bulk, &[3]).await;

        let (started, wait) = oneshot::channel();
        let consumer = tokio::spawn(async move {
            let _held = received;
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        wait.await.unwrap();
        assert!(driver.returned_credits.try_recv().is_err());
        consumer.abort();
        assert!(consumer.await.unwrap_err().is_cancelled());
        assert_eq!(bulk.commands.capacity(), 0);
        driver
            .flow
            .consumed(driver.returned_credits.try_recv().unwrap());
        assert!(matches!(
            driver.flow.next_frame(),
            Some(Frame::Credit { stream, amount })
                if stream == BULK && amount.get() as usize == CHUNK_OVERHEAD + 1
        ));
    })
    .await
    .expect("consumer cancellation lost a charged chunk");
}

#[test]
fn cancellation_discards_staged_data_until_the_first_wire_byte() {
    let mut outbound = Outbound::default();
    let mut writer = Codec::default();
    let data = || Frame::Data {
        stream: BULK,
        bytes: vec![3],
    };
    outbound.stage(data(), &mut writer).unwrap();
    outbound.discard_data(BULK);
    assert!(!outbound.pending());

    outbound.stage(data(), &mut writer).unwrap();
    outbound.written = 1;
    outbound.discard_data(BULK);
    assert!(outbound.pending());
    assert_eq!(outbound.written, 1);
}

#[tokio::test]
async fn large_transfer_resumes_on_credit_over_partial_socket_writes() {
    timeout(TEST_DEADLINE, async {
        let (left_socket, right_socket) = UnixStream::pair().unwrap();
        let capacity: libc::c_int = 4096;
        // SAFETY: the socket belongs to this fixture and capacity supplies
        // the initialized integer expected by SO_SNDBUF.
        let configured = unsafe {
            libc::setsockopt(
                left_socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&capacity as *const libc::c_int).cast(),
                std::mem::size_of_val(&capacity) as _,
            )
        };
        assert_eq!(configured, 0, "{}", io::Error::last_os_error());
        let mut left = Endpoint::open(left_socket);
        let mut right = Endpoint::open(right_socket);
        let page_size = BULK_WINDOW as usize / 4 - CHUNK_OVERHEAD;
        let page = vec![5; page_size];
        let total = crate::terminal::ipc::MAX_FRAME_BYTES;
        let mut remaining = total;
        while remaining > 0 {
            let batch = remaining.min(4 * page_size);
            let page_sizes = (0..batch)
                .step_by(page_size)
                .map(|offset| (batch - offset).min(page_size));
            for size in page_sizes.clone() {
                left.bulk.queue(&page[..size]).await.unwrap();
            }
            for size in page_sizes {
                drop(read_chunk(&mut right.bulk, &page[..size]).await);
            }

            // This reply follows the pending bulk credits on the same
            // socket. It gives the test a barrier before queueing more.
            right.control.queue(b"drained").await.unwrap();
            drop(read_chunk(&mut left.control, b"drained").await);
            remaining -= batch;
        }

        left.bulk.finish().await.unwrap();
        assert!(matches!(
            right.bulk.receive().await,
            Some(LaneEvent::Finished)
        ));
        assert!(right.bulk.receive().await.is_none());
        right.bulk.queue(b"complete").await.unwrap();
        drop(read_chunk(&mut left.bulk, b"complete").await);
        right.bulk.finish().await.unwrap();
        assert!(matches!(
            left.bulk.receive().await,
            Some(LaneEvent::Finished)
        ));
        close(left, right).await;
    })
    .await
    .expect("large transfer did not make progress");
}

#[tokio::test]
async fn closing_the_socket_ends_its_lanes() {
    timeout(TEST_DEADLINE, async {
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut endpoint = Endpoint::open(socket);
        drop(peer);
        assert!(matches!(
            endpoint.task.await.unwrap(),
            Err(DriverError::Disconnected)
        ));
        assert!(endpoint.control.receive().await.is_none());
        assert!(endpoint.bulk.receive().await.is_none());
        assert!(matches!(
            endpoint.control.queue(b"stale").await,
            Err(LaneError::Closed)
        ));
    })
    .await
    .expect("disconnect kept a lane running");
}
