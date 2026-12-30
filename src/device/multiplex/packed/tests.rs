use super::super::tests::Attended;
use super::super::{HEADER, Outbound, WINDOW};
use super::*;
use std::{
    fs::File,
    io::{Read, Seek},
};

/// Bytes in which nothing repeats, as in a picture.
fn noise(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        })
        .collect()
}

/// What a pipe that takes everything gets.
fn flushed(outbound: &mut Outbound) -> Vec<u8> {
    let mut pipe: File = tempfile::tempfile().unwrap();
    outbound.flush(&mut pipe).unwrap();
    pipe.rewind().unwrap();
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes).unwrap();
    bytes
}

fn unpacked(unpacker: &mut Unpacker, bytes: &[u8]) -> Vec<(Kind, u32, Vec<u8>)> {
    unpacker.arriving.extend(bytes);
    std::iter::from_fn(|| unpacker.next().unwrap())
        .map(|frame| (frame.kind, frame.stream, frame.payload))
        .collect()
}

/// A session is packed once the window asks, plain again after a handover to
/// a version that doesn't pack, and packed again after another. The window
/// reads one session, wherever the pipe cuts it.
#[test]
fn frames_keep_their_order_whether_packed_or_not() {
    let said = (0..60)
        .map(|index| (Kind::Data, index, noise(index as usize * 1000, 7)))
        .collect::<Vec<_>>();
    let mut outbound = Outbound::default();
    let mut bytes = Vec::new();
    for (index, (kind, stream, payload)) in said.iter().enumerate() {
        match index {
            10 | 50 => outbound.pack(LOOK_BACK).unwrap(),
            40 => {
                assert!(outbound.len() > 2 * AT_ONCE);
                outbound.stop_packing().unwrap();
                assert_eq!(outbound.len(), outbound.bytes.len());
            }
            _ => {}
        }
        outbound.push(*kind, *stream, payload);
        if index == 20 {
            bytes.extend(flushed(&mut outbound));
        }
    }
    bytes.extend(flushed(&mut outbound));
    assert!(outbound.is_empty());

    let mut unpacker = Unpacker::default();
    let arrived = bytes
        .chunks(4099)
        .flat_map(|piece| unpacked(&mut unpacker, piece))
        .collect::<Vec<_>>();
    assert!(arrived == said, "{} of {}", arrived.len(), said.len());
}

/// As when a window goes back to a chat: its messages, sent again after those
/// of forty others.
#[test]
fn what_was_sent_before_costs_next_to_nothing() {
    const MESSAGES: usize = 350 * 1024;
    let mut outbound = Outbound::default();
    outbound.pack(LOOK_BACK).unwrap();
    let mut unpacker = Unpacker::default();
    let mut sizes = Vec::new();
    for chat in (1..=41).chain([1]) {
        let messages = noise(MESSAGES, chat);
        for part in messages.chunks(MAX_PAYLOAD) {
            outbound.push(Kind::Data, 1, part);
        }
        let bytes = flushed(&mut outbound);
        sizes.push(bytes.len());
        let arrived = unpacked(&mut unpacker, &bytes);
        assert!(arrived.into_iter().flat_map(|frame| frame.2).eq(messages));
    }
    assert!(sizes[..41].iter().all(|&size| size > MESSAGES));
    assert!(sizes[41] < 4096, "{} bytes", sizes[41]);
}

/// Every version since 0.2.7 repeats a ping whole, and none before this one
/// sends more than its first eight bytes.
#[test]
fn a_ping_says_how_far_its_window_looks_back() {
    let ping = ping(0x0102_0304_0506_0708);
    assert_eq!(ping, [1, 2, 3, 4, 5, 6, 7, 8, LOOK_BACK]);
    assert_eq!(asked(&ping), Some(LOOK_BACK));
    assert_eq!(asked(&ping[..TOKEN]), None);
    assert_eq!(asked(&[0; TOKEN + 1]), None);

    // A later version may look further back, and say more.
    assert_eq!(asked(&[&[9; TOKEN][..], &[27, 1, 2]].concat()), Some(27));
    let mut outbound = Outbound::default();
    outbound.pack(27).unwrap();
    outbound.push(Kind::Eof, 5, &[]);
    assert_eq!(
        unpacked(&mut Unpacker::default(), &flushed(&mut outbound)),
        [(Kind::Eof, 5, Vec::new())]
    );
}

/// Whatever comes from a device, a window takes no more memory for it than
/// for a session.
#[test]
fn what_no_device_says_is_refused() {
    let refusal = |bytes: VecDeque<u8>| {
        let mut unpacker = Unpacker::default();
        unpacker.arriving.extend(&Vec::from(bytes));
        loop {
            match unpacker.next() {
                Ok(Some(_)) => {}
                Ok(None) => return None,
                Err(error) => return Some(error.to_string()),
            }
        }
    };
    let packed = |content: usize, look_back: u8| {
        let mut stream = write::Encoder::new(Vec::new(), LEVEL).unwrap();
        stream.window_log(look_back.into()).unwrap();
        stream.write_all(&vec![0; content]).unwrap();
        let mut bytes = VecDeque::new();
        put_packed(&mut bytes, &stream.finish().unwrap());
        bytes
    };
    assert_eq!(refusal(packed(HEADER, LOOK_BACK)), None);
    assert_eq!(refusal(packed(AT_ONCE, LOOK_BACK)), None);
    let holds_too_much = refusal(packed(AT_ONCE + 1, LOOK_BACK)).unwrap();
    assert!(
        holds_too_much.contains("more than allowed"),
        "{holds_too_much}"
    );
    let looks_too_far = refusal(packed(HEADER, LOOK_BACK + 1)).unwrap();
    assert!(looks_too_far.contains("too much memory"), "{looks_too_far}");
    let mut plain = VecDeque::new();
    put(&mut plain, Kind::Packed, 0, b"not packed");
    assert!(refusal(plain).is_some());
}

/// Any window before this one gets everything as it is.
#[test]
fn a_device_packs_only_for_a_window_that_asks() {
    let mut window = Attended::start();
    let mut daemon = window.open(1);
    window.ping();
    daemon.write_all(b"as it is").unwrap();
    assert_eq!(window.frame().unwrap().payload, b"as it is");
    assert!(!window.decoder.has_unpacked());

    // Asked again, it goes on with the stream it has.
    for token in 3..5 {
        window.say(Kind::Ping, 0, &ping(token));
        let answer = window.frame().unwrap();
        assert_eq!(
            (answer.kind, &answer.payload[..]),
            (Kind::Pong, &ping(token)[..])
        );
    }
    assert!(window.decoder.has_unpacked());
    let messages = noise(WINDOW / 4, 5);
    daemon.write_all(&messages).unwrap();
    let mut arrived = Vec::new();
    while arrived.len() < messages.len() {
        arrived.extend(window.frame().unwrap().payload);
    }
    assert!(arrived == messages);
}
