//! What a device says, packed by a compressor that remembers the last
//! megabytes of it.
//!
//! Most of what crosses a link crossed it before. Each change of a chat at work
//! lists its commands and skills and names every message, those of its subagents
//! too, and a chat that is attached again brings its messages again. SSH
//! compresses as well, but looks back only 32 KiB, which seldom reaches the last
//! time.
//!
//! One zstd stream runs through the whole session, cut into frames of
//! [`Kind::Packed`] whose content is ordinary frames. Only the device packs:
//! what it is sent is little. A window asks for it in each of its pings, which
//! say how far it looks back ([`ping`]). Every version since 0.2.7 sends a
//! ping's payload back unread, so one that can't pack takes no notice.
use super::{Decoder, Frame, Kind, MAX_PAYLOAD, protocol, put};
use std::{
    collections::VecDeque,
    io::{self, Write},
};
use zstd::stream::write;

/// How far back both ends look, as a power of two: 16 MiB, which is also what
/// each session takes of either computer's memory. A busy session took an
/// eighth more with half of it, and hardly less with twice as much.
const LOOK_BACK: u8 = 24;
/// The least that zstd can.
const LEAST_LOOK_BACK: u8 = 10;
/// The levels above find little more in what a session carries, and the ones
/// below miss repeats.
const LEVEL: i32 = 3;
/// How much is packed at a time, and so the most that a packed frame holds. A
/// window ends a session that brings one with more, so a later version can't
/// raise this unless the window asks for it.
const AT_ONCE: usize = 256 * 1024;
/// How much of a ping tells it from others.
const TOKEN: usize = size_of::<u64>();

/// The payload of a ping, which the answer to it repeats.
pub(super) fn ping(token: u64) -> [u8; TOKEN + 1] {
    let mut payload = [LOOK_BACK; TOKEN + 1];
    payload[..TOKEN].copy_from_slice(&token.to_be_bytes());
    payload
}

/// How far back the window that sent this ping looks, if it unpacks.
pub(super) fn asked(ping: &[u8]) -> Option<u8> {
    ping.get(TOKEN)
        .copied()
        .filter(|&look_back| look_back >= LEAST_LOOK_BACK)
}

/// The device's end.
pub(super) struct Packer {
    /// Framed bytes to pack.
    waiting: VecDeque<u8>,
    stream: write::Encoder<'static, Vec<u8>>,
}

impl Packer {
    pub(super) fn new(look_back: u8) -> io::Result<Self> {
        let mut stream = write::Encoder::new(Vec::new(), LEVEL)?;
        stream.window_log(look_back.min(LOOK_BACK).into())?;
        Ok(Self {
            waiting: VecDeque::new(),
            stream,
        })
    }

    pub(super) fn push(&mut self, kind: Kind, stream: u32, payload: &[u8]) {
        put(&mut self.waiting, kind, stream, payload);
    }

    pub(super) fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Packs the next of what waits, so that the window can read all of it
    /// once it has what is added to `bytes`.
    pub(super) fn pack(&mut self, bytes: &mut VecDeque<u8>) -> io::Result<()> {
        let count = self.waiting.len().min(AT_ONCE);
        let (front, back) = self.waiting.as_slices();
        let front = &front[..count.min(front.len())];
        self.stream.write_all(front)?;
        self.stream.write_all(&back[..count - front.len()])?;
        self.stream.flush()?;
        self.waiting.drain(..count);
        put_packed(bytes, &std::mem::take(self.stream.get_mut()));
        Ok(())
    }

    /// Packs all that waits and ends the stream, after which the session may
    /// go on without a word about it.
    pub(super) fn finish(mut self, bytes: &mut VecDeque<u8>) -> io::Result<()> {
        while !self.waiting.is_empty() {
            self.pack(bytes)?;
        }
        put_packed(bytes, &self.stream.finish()?);
        Ok(())
    }
}

fn put_packed(bytes: &mut VecDeque<u8>, packed: &[u8]) {
    for part in packed.chunks(MAX_PAYLOAD) {
        put(bytes, Kind::Packed, 0, part);
    }
}

/// The window's end: what a device says, packed or not.
#[derive(Default)]
pub(super) struct Unpacker {
    /// Frames as they arrive.
    pub(super) arriving: Decoder,
    /// Those that arrived packed, once any did.
    packed: Option<write::Decoder<'static, Unpacked>>,
}

impl Unpacker {
    #[cfg(test)]
    pub(super) fn has_unpacked(&self) -> bool {
        self.packed.is_some()
    }

    pub(super) fn next(&mut self) -> io::Result<Option<Frame>> {
        loop {
            if let Some(packed) = &mut self.packed
                && let Some(frame) = packed.get_mut().frames.next()?
            {
                return Ok(Some(frame));
            }
            match self.arriving.next()? {
                Some(frame) if frame.kind == Kind::Packed => self.unpack(&frame.payload)?,
                next => return Ok(next),
            }
        }
    }

    fn unpack(&mut self, packed: &[u8]) -> io::Result<()> {
        let stream = match &mut self.packed {
            Some(stream) => stream,
            none => {
                let mut stream = write::Decoder::new(Unpacked::default())?;
                stream.window_log_max(LOOK_BACK.into())?;
                none.insert(stream)
            }
        };
        stream.get_mut().room = AT_ONCE;
        stream.write_all(packed)?;
        stream.flush()
    }
}

#[derive(Default)]
struct Unpacked {
    frames: Decoder,
    /// How much more the frame being unpacked may hold.
    room: usize,
}

impl Write for Unpacked {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.room = self
            .room
            .checked_sub(bytes.len())
            .ok_or_else(|| protocol("a packed frame that holds more than allowed"))?;
        self.frames.extend(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
