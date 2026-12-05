use std::{io, os::unix::net::UnixStream};

use super::*;

fn id(value: u32) -> StreamId {
    StreamId::new(value).unwrap()
}

fn register_pair(
    left: &mut Flow,
    right: &mut Flow,
    streams: impl IntoIterator<Item = (StreamId, Traffic)>,
) {
    for (stream, traffic) in streams {
        left.register(stream, traffic).unwrap();
        right.register(stream, traffic).unwrap();
    }
}

#[test]
fn an_unread_bulk_stream_cannot_block_an_interactive_reply() {
    let mut sender = Flow::default();
    let mut receiver = Flow::default();
    let bulk = id(1);
    let control = id(2);
    register_pair(
        &mut sender,
        &mut receiver,
        [(bulk, Traffic::Bulk), (control, Traffic::Control)],
    );
    let mut writer = Codec::default();
    let mut reader = Codec::default();
    let (mut sending_socket, mut receiving_socket) = UnixStream::pair().unwrap();

    let page = vec![3; 4096 - CHUNK_OVERHEAD];
    let mut withheld = Vec::new();
    for _ in 0..BULK_WINDOW as usize / 4096 {
        sender.queue_data(bulk, &page).unwrap();
        writer
            .write(&mut sending_socket, &sender.next_frame().unwrap())
            .unwrap();
        match receiver
            .receive(reader.read(&mut receiving_socket).unwrap().unwrap())
            .unwrap()
        {
            Received::Data(chunk) => withheld.push(chunk),
            _ => panic!("expected a bulk page"),
        }
    }
    assert!(receiver.next_frame().is_none());
    assert_eq!(sender.queue_data(bulk, &page), Err(FlowError::WouldBlock));

    sender.queue_data(control, b"workspace reply").unwrap();
    writer
        .write(&mut sending_socket, &sender.next_frame().unwrap())
        .unwrap();
    let Received::Data(reply) = receiver
        .receive(reader.read(&mut receiving_socket).unwrap().unwrap())
        .unwrap()
    else {
        panic!("expected the interactive reply");
    };
    assert_eq!(reply.stream(), control);
    assert_eq!(reply.bytes(), b"workspace reply");
    receiver.consumed(reply);

    for chunk in withheld {
        assert_eq!(chunk.stream(), bulk);
        assert_eq!(chunk.bytes(), page);
        receiver.consumed(chunk);
    }
    assert_eq!(sender.queue_data(bulk, &page), Err(FlowError::WouldBlock));
    for _ in 0..2 {
        reader
            .write(&mut receiving_socket, &receiver.next_frame().unwrap())
            .unwrap();
        assert!(matches!(
            sender
                .receive(writer.read(&mut sending_socket).unwrap().unwrap())
                .unwrap(),
            Received::Transport
        ));
    }
    assert!(receiver.next_frame().is_none());
    sender.queue_data(bulk, &page).unwrap();
}

#[test]
fn writer_reserves_bytes_for_interactive_data_and_round_robins_bulk() {
    let mut sender = Flow::default();
    let control = id(1);
    sender.register(control, Traffic::Control).unwrap();

    let page = vec![1; 64 * 1024 - CHUNK_OVERHEAD];
    let bulk_pages = (MAX_QUEUED_BYTES - CONTROL_RESERVE) / (page.len() + CHUNK_OVERHEAD);
    for index in 0..bulk_pages {
        let bulk = id(index as u32 / 4 + 2);
        if index % 4 == 0 {
            sender.register(bulk, Traffic::Bulk).unwrap();
        }
        sender.queue_data(bulk, &page).unwrap();
    }
    let spare_bulk = id(bulk_pages as u32 + 2);
    sender.register(spare_bulk, Traffic::Bulk).unwrap();
    assert_eq!(
        sender.queue_data(spare_bulk, b"b"),
        Err(FlowError::WouldBlock)
    );
    sender.queue_data(control, b"c").unwrap();

    assert!(matches!(sender.next_frame(), Some(Frame::Data { stream, .. }) if stream == control));
    assert!(matches!(sender.next_frame(), Some(Frame::Data { stream, .. }) if stream == id(2)));
    assert!(matches!(sender.next_frame(), Some(Frame::Data { stream, .. }) if stream == id(3)));
}

#[test]
fn writer_reserves_frame_slots_even_for_one_byte_chunks() {
    let mut sender = Flow::default();
    let control = id(1);
    let bulk = id(2);
    sender.register(control, Traffic::Control).unwrap();
    sender.register(bulk, Traffic::Bulk).unwrap();
    let bulk_slots = MAX_QUEUED_CHUNKS - RESERVED_CONTROL_CHUNKS;
    for _ in 0..bulk_slots {
        sender.queue_data(bulk, b"b").unwrap();
    }
    assert_eq!(sender.queue_data(bulk, b"x"), Err(FlowError::WouldBlock));
    for _ in 0..RESERVED_CONTROL_CHUNKS {
        sender.queue_data(control, b"c").unwrap();
    }
    assert_eq!(sender.queue_data(bulk, b"x"), Err(FlowError::WouldBlock));
    assert_eq!(sender.queue_data(control, b"x"), Err(FlowError::WouldBlock));

    for _ in 0..MAX_CONTROL_BURST {
        assert!(
            matches!(sender.next_frame(), Some(Frame::Data { stream, .. }) if stream == control)
        );
    }
    assert!(matches!(sender.next_frame(), Some(Frame::Data { stream, .. }) if stream == bulk));
}

#[test]
fn credits_cannot_starve_queued_replies() {
    let mut flow = Flow::default();
    let control = id(1);
    flow.register(control, Traffic::Control).unwrap();
    flow.queue_data(control, b"reply").unwrap();

    for index in 0..=MAX_CONTROL_BURST {
        let bulk = id(index as u32 + 2);
        flow.register(bulk, Traffic::Bulk).unwrap();
        let Received::Data(chunk) = flow
            .receive(Frame::Data {
                stream: bulk,
                bytes: vec![1],
            })
            .unwrap()
        else {
            panic!("expected bulk data to credit");
        };
        flow.consumed(chunk);
    }

    for _ in 0..MAX_CONTROL_BURST {
        assert!(matches!(flow.next_frame(), Some(Frame::Credit { .. })));
    }
    assert!(matches!(flow.next_frame(), Some(Frame::Data { stream, .. }) if stream == control));
    assert!(matches!(flow.next_frame(), Some(Frame::Credit { .. })));
}

#[test]
fn a_large_transfer_runs_in_bounded_pages() {
    let mut sender = Flow::default();
    let mut receiver = Flow::default();
    let bulk = id(1);
    register_pair(&mut sender, &mut receiver, [(bulk, Traffic::Bulk)]);
    let mut codec = Codec::default();
    let mut bytes = Vec::new();
    let page = vec![5; MAX_CHUNK_BYTES];
    let mut transferred = 0;
    // An eight-MiB logical response is larger than either stream's window and
    // the writer's aggregate budget. Only one page sits in this fixture's pipe.
    for _ in 0..super::super::MAX_FRAME_BYTES / MAX_CHUNK_BYTES {
        sender.queue_data(bulk, &page).unwrap();
        bytes.clear();
        codec
            .write(&mut bytes, &sender.next_frame().unwrap())
            .unwrap();
        let Received::Data(chunk) = receiver
            .receive(codec.read(&mut bytes.as_slice()).unwrap().unwrap())
            .unwrap()
        else {
            panic!("expected a bulk page");
        };
        assert_eq!(chunk.bytes(), page);
        transferred += chunk.bytes().len();
        receiver.consumed(chunk);
        assert!(matches!(
            sender.receive(receiver.next_frame().unwrap()).unwrap(),
            Received::Transport
        ));
    }
    assert_eq!(transferred, super::super::MAX_FRAME_BYTES);
}

#[test]
fn finish_keeps_data_order_and_allows_the_peer_to_finish_later() {
    let mut left = Flow::default();
    let mut right = Flow::default();
    let bulk = id(1);
    register_pair(&mut left, &mut right, [(bulk, Traffic::Bulk)]);
    left.queue_data(bulk, b"request").unwrap();
    left.finish(bulk).unwrap();
    assert_eq!(left.queue_data(bulk, b"late"), Err(FlowError::StreamClosed));

    let Received::Data(request) = right.receive(left.next_frame().unwrap()).unwrap() else {
        panic!("expected data before finish");
    };
    assert_eq!(request.bytes(), b"request");
    assert!(matches!(
        right.receive(left.next_frame().unwrap()).unwrap(),
        Received::Finished(stream) if stream == bulk
    ));
    right.consumed(request);
    right.queue_data(bulk, b"reply").unwrap();
    right.finish(bulk).unwrap();
    assert!(matches!(
        left.receive(right.next_frame().unwrap()).unwrap(),
        Received::Data(chunk) if chunk.bytes() == b"reply"
    ));
    assert!(matches!(
        left.receive(right.next_frame().unwrap()).unwrap(),
        Received::Finished(stream) if stream == bulk
    ));
    assert!(left.streams.is_empty());
    assert!(right.streams.is_empty());
}

#[test]
fn cancel_releases_its_queue_and_ignores_in_flight_frames() {
    let mut left = Flow::default();
    let mut right = Flow::default();
    let cancelled = id(1);
    let kept = id(2);
    register_pair(
        &mut left,
        &mut right,
        [(cancelled, Traffic::Bulk), (kept, Traffic::Bulk)],
    );
    left.queue_data(cancelled, b"withdrawn").unwrap();
    left.queue_data(kept, b"keep").unwrap();
    right.queue_data(cancelled, b"already sending").unwrap();
    let in_flight = right.next_frame().unwrap();
    right.queue_data(cancelled, b"discard on cancel").unwrap();

    left.cancel(cancelled).unwrap();
    left.cancel(cancelled).unwrap();
    assert_eq!(left.queued_chunks, 1);
    assert!(matches!(
        right.receive(left.next_frame().unwrap()).unwrap(),
        Received::Cancelled(stream) if stream == cancelled
    ));
    assert!(right.next_frame().is_none());
    assert!(matches!(
        left.receive(in_flight).unwrap(),
        Received::Transport
    ));
    assert_eq!(
        left.register(cancelled, Traffic::Bulk),
        Err(FlowError::ReusedStream)
    );
    assert!(matches!(
        right.receive(left.next_frame().unwrap()).unwrap(),
        Received::Data(chunk) if chunk.bytes() == b"keep"
    ));
    assert!(left.next_frame().is_none());
}

#[test]
fn stale_consumers_do_not_grant_credit_after_reconnect() {
    let budget = ReceiveBudget::default();
    let mut receiver = Flow::with_receive_budget(budget.clone());
    let stream = id(1);
    receiver.register(stream, Traffic::Bulk).unwrap();
    let Received::Data(old_chunk) = receiver
        .receive(Frame::Data {
            stream,
            bytes: vec![1],
        })
        .unwrap()
    else {
        panic!("expected a chunk");
    };

    drop(receiver);
    let mut replacement = Flow::with_receive_budget(budget);
    replacement.register(stream, Traffic::Bulk).unwrap();
    replacement.consumed(old_chunk);
    assert!(replacement.next_frame().is_none());
}

#[test]
fn retired_chunks_keep_their_receive_reservation_across_reconnects() {
    let budget = ReceiveBudget::default();
    let mut first = Flow::with_receive_budget(budget.clone());
    let mut withheld = Vec::new();
    let bulk_windows = ((MAX_RECEIVE_BYTES - CONTROL_RESERVE) / BULK_WINDOW as usize) as u32;
    for ordinal in 1..=bulk_windows {
        let stream = id(ordinal);
        first.register(stream, Traffic::Bulk).unwrap();
        let Received::Data(chunk) = first
            .receive(Frame::Data {
                stream,
                bytes: vec![1],
            })
            .unwrap()
        else {
            panic!("expected a chunk");
        };
        withheld.push(chunk);
        first.finish(stream).unwrap();
        assert!(matches!(first.next_frame(), Some(Frame::Finish { .. })));
        assert!(matches!(
            first.receive(Frame::Finish { stream }).unwrap(),
            Received::Finished(_)
        ));
    }
    assert!(first.streams.is_empty());
    assert_eq!(
        first.register(id(bulk_windows + 1), Traffic::Bulk),
        Err(FlowError::ReceiveLimit)
    );
    drop(first);

    let mut replacement = Flow::with_receive_budget(budget);
    assert_eq!(
        replacement.register(id(1), Traffic::Bulk),
        Err(FlowError::ReceiveLimit)
    );
    replacement.register(id(1), Traffic::Control).unwrap();
    assert!(matches!(
        replacement.receive(Frame::Data { stream: id(1), bytes: vec![2] }),
        Ok(Received::Data(chunk)) if chunk.bytes() == [2]
    ));
    drop(withheld.pop().unwrap());
    // The control reservation also consumes receive budget. One released
    // bulk window cannot leave the original reserve after adding the control.
    assert_eq!(
        replacement.register(id(2), Traffic::Bulk),
        Err(FlowError::ReceiveLimit)
    );
    drop(withheld.pop().unwrap());
    replacement.register(id(2), Traffic::Bulk).unwrap();
}

#[test]
fn peers_cannot_credit_unsent_bytes_or_exceed_receive_windows() {
    let mut flow = Flow::default();
    let stream = id(1);
    flow.register(stream, Traffic::Control).unwrap();
    flow.queue_data(stream, b"first").unwrap();
    let amount = id(1);
    assert!(matches!(
        flow.receive(Frame::Credit { stream, amount }),
        Err(FlowError::InvalidCredit)
    ));
    assert_eq!(
        flow.queue_data(stream, &[0; CONTROL_WINDOW as usize]),
        Err(FlowError::ChunkSize)
    );
    let bytes = vec![0; Traffic::Control.max_chunk_bytes()];
    assert!(matches!(
        flow.receive(Frame::Data { stream, bytes }),
        Ok(Received::Data(_))
    ));
    assert!(matches!(
        flow.receive(Frame::Data {
            stream,
            bytes: vec![0]
        }),
        Err(FlowError::InvalidCredit)
    ));
    assert!(matches!(
        flow.receive(Frame::Finish { stream: id(2) }),
        Err(FlowError::UnknownStream)
    ));
}

#[test]
fn codec_bounds_frames_before_reading_or_writing_payload() {
    let mut codec = Codec::default();
    let prefix = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
    assert!(matches!(
        codec.read(&mut prefix.as_slice()),
        Err(FrameError::InvalidLength { .. })
    ));
    let frame = Frame::Data {
        stream: id(1),
        bytes: vec![0; MAX_FRAME_BYTES + 1],
    };
    let mut output = Vec::new();
    assert!(matches!(
        codec.write(&mut output, &frame),
        Err(FrameError::InvalidLength { .. })
    ));
    assert!(output.is_empty());
    assert!(matches!(
        Codec::default().read(&mut &[0u8][..]),
        Err(FrameError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof
    ));
}
