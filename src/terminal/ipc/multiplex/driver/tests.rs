use std::{num::NonZeroU32, os::fd::AsRawFd, time::Duration};

use tokio::{task::JoinHandle, time::timeout};

use super::*;
use crate::terminal::ipc::multiplex::BULK_WINDOW;

const TEST_DEADLINE: Duration = Duration::from_secs(15);

struct Endpoint {
    control: Lane,
    bulk: Lane,
    task: JoinHandle<Result<(), DriverError>>,
}

impl Endpoint {
    fn open(socket: UnixStream) -> Self {
        let control = NonZeroU32::new(1).unwrap();
        let bulk = NonZeroU32::new(2).unwrap();
        let (driver, mut lanes) = Driver::new(
            socket,
            ReceiveBudget::default(),
            [(control, Traffic::Control), (bulk, Traffic::Bulk)],
        )
        .unwrap();
        Self {
            control: lanes.remove(&control).unwrap(),
            bulk: lanes.remove(&bulk).unwrap(),
            task: tokio::spawn(driver.run()),
        }
    }
}

async fn read_chunk(lane: &mut Lane, expected: &[u8]) -> Chunk {
    let Some(LaneEvent::Data(chunk)) = lane.receive().await else {
        panic!("expected data on this lane");
    };
    assert_eq!(chunk.bytes(), expected);
    chunk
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
        let status = read_chunk(&mut right.control, b"status").await;
        right.control.consumed(status).await.unwrap();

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
        let reply = read_chunk(&mut left_control, b"still connected").await;
        left_control.consumed(reply).await.unwrap();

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
                let chunk = read_chunk(&mut right.bulk, &page[..size]).await;
                right.bulk.consumed(chunk).await.unwrap();
            }

            // This reply follows the pending bulk credits on the same
            // socket. It gives the test a barrier before queueing more.
            right.control.queue(b"drained").await.unwrap();
            let receipt = read_chunk(&mut left.control, b"drained").await;
            left.control.consumed(receipt).await.unwrap();
            remaining -= batch;
        }

        left.bulk.finish().await.unwrap();
        assert!(matches!(
            right.bulk.receive().await,
            Some(LaneEvent::Finished)
        ));
        assert!(right.bulk.receive().await.is_none());
        right.bulk.queue(b"complete").await.unwrap();
        let receipt = read_chunk(&mut left.bulk, b"complete").await;
        left.bulk.consumed(receipt).await.unwrap();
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
