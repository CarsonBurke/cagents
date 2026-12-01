//! The link between a window's browser host and the daemon that agents drive
//! its panes through.
//!
//! The window starts its CEF host with a DevTools pipe on the host's file
//! descriptors 3 and 4, and keeps the pipe for the host's lifetime: closing
//! it once ends DevTools in that host for good. A thread of the window relays
//! the pipe's messages, whole, over a socket whose other end it hands the
//! daemon with [`super::Request::Relay`]. So DevTools traffic never passes
//! through the window's event loop, and a daemon that restarts finds the
//! same browser behind a new socket, never half a message.
//!
//! Every frame on the socket is a little-endian `u32` length, then a kind
//! byte and its body:
//!
//! - [`Kind::Cdp`]: one DevTools message, in either direction, as the pipe
//!   carries it without its NUL terminator.
//! - [`Kind::Notice`]: from the window only, a [`Notice`] in JSON: which
//!   DevTools target an agent's pane is.
//! - [`Kind::Report`]: from the daemon only, a [`Report`] in JSON: which
//!   panes an agent is connected to. The daemon sends none until the window
//!   asks with [`Notice::Reports`], so a window that predates them, which
//!   would end the relay at a frame of a kind it doesn't know, gets none;
//!   a daemon that predates them ignores the notice.
//!
//! The daemon alone decides what an agent may reach; the window passes every
//! message through and reports only the panes that run in an agent's profile.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::model::BrowserId;

/// The largest frame body either side sends: a DevTools message of up to
/// 64 MiB, as a full-page screenshot can be, and its kind byte.
pub const MAX_FRAME: usize = (64 << 20) + 1;

/// What a frame carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Cdp,
    Notice,
    Report,
}

impl Kind {
    fn byte(self) -> u8 {
        match self {
            Self::Cdp => 0,
            Self::Notice => 1,
            Self::Report => 2,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Cdp),
            1 => Some(Self::Notice),
            2 => Some(Self::Report),
            _ => None,
        }
    }
}

/// What the window tells the daemon about its agents' panes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "notice")]
pub enum Notice {
    /// Pane `browser`, which runs in an agent's profile, is DevTools target
    /// `target` now. A pane that reopens, as after hibernation, is a new
    /// target.
    Target { browser: BrowserId, target: String },
    /// Pane `browser` has no browser in the host any more.
    Gone { browser: BrowserId },
    /// The window reads [`Report`]s: send them.
    Reports,
}

/// What the daemon tells a window about its agents' panes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "report")]
pub enum Report {
    /// The window's panes on which an agent's DevTools connection has a
    /// session now: every one, replacing what the last report said. A
    /// window whose relay ends has none.
    Connected { browsers: Vec<BrowserId> },
}

/// The five bytes that start a frame of `kind` whose body is `body` bytes.
pub fn header(kind: Kind, body: usize) -> io::Result<[u8; 5]> {
    let length = body
        .checked_add(1)
        .filter(|length| *length <= MAX_FRAME)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "DevTools frame too large"))?;
    let mut header = [0; 5];
    header[..4].copy_from_slice(&(length as u32).to_le_bytes());
    header[4] = kind.byte();
    Ok(header)
}

/// Writes one frame. Callers that share a socket hold its lock across the
/// call, so frames never interleave.
pub fn write_frame(writer: &mut impl Write, kind: Kind, body: &[u8]) -> io::Result<()> {
    writer.write_all(&header(kind, body.len())?)?;
    writer.write_all(body)
}

/// Writes a [`Notice`] frame.
pub fn write_notice(writer: &mut impl Write, notice: &Notice) -> io::Result<()> {
    let body = serde_json::to_vec(notice).map_err(io::Error::other)?;
    write_frame(writer, Kind::Notice, &body)
}

/// Writes a [`Report`] frame.
pub fn write_report(writer: &mut impl Write, report: &Report) -> io::Result<()> {
    let body = serde_json::to_vec(report).map_err(io::Error::other)?;
    write_frame(writer, Kind::Report, &body)
}

/// The length and kind a frame's header gives, checked.
fn parse_header(header: [u8; 5]) -> io::Result<(usize, Kind)> {
    let length = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "DevTools frame of an invalid length",
        ));
    }
    let kind = Kind::from_byte(header[4]).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "DevTools frame of an unknown kind",
        )
    })?;
    Ok((length - 1, kind))
}

/// Reads one frame into `body`, replacing what it held. `Ok(None)` at a clean
/// end of the stream; a frame cut short, too large or of an unknown kind is
/// an error, after which the stream is unusable.
pub fn read_frame(reader: &mut impl Read, body: &mut Vec<u8>) -> io::Result<Option<Kind>> {
    let mut header = [0; 5];
    let mut read = 0;
    while read < header.len() {
        match reader.read(&mut header[read..]) {
            Ok(0) if read == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let (length, kind) = parse_header(header)?;
    body.clear();
    body.resize(length, 0);
    reader.read_exact(body)?;
    Ok(Some(kind))
}

/// The first whole frame at the start of `bytes`, as a nonblocking reader
/// gathers them: its kind, its body and how many bytes it took. `Ok(None)`
/// while it is still incomplete.
pub fn split_frame(bytes: &[u8]) -> io::Result<Option<(Kind, &[u8], usize)>> {
    let Some(header) = bytes.first_chunk::<5>() else {
        return Ok(None);
    };
    let (length, kind) = parse_header(*header)?;
    Ok(bytes
        .get(5..5 + length)
        .map(|body| (kind, body, 5 + length)))
}

/// Splits what a DevTools pipe delivers into its NUL-terminated messages.
#[derive(Default)]
pub struct PipeMessages {
    pending: Vec<u8>,
    /// The message being read outgrew [`MAX_FRAME`]: its bytes are dropped
    /// up to its terminator.
    skipping: bool,
}

impl PipeMessages {
    /// Takes `bytes` read from the pipe and calls `message` with each message
    /// they complete, in order. A message larger than a frame carries is
    /// dropped whole, and the next one starts clean.
    pub fn push(&mut self, mut bytes: &[u8], mut message: impl FnMut(&[u8])) {
        while let Some(end) = bytes.iter().position(|byte| *byte == 0) {
            if !self.skipping {
                if self.pending.is_empty() {
                    message(&bytes[..end]);
                } else {
                    self.pending.extend_from_slice(&bytes[..end]);
                    message(&self.pending);
                }
            }
            self.pending.clear();
            self.skipping = false;
            bytes = &bytes[end + 1..];
        }
        if self.skipping {
            return;
        }
        if self.pending.len() + bytes.len() >= MAX_FRAME {
            self.pending = Vec::new();
            self.skipping = true;
        } else {
            self.pending.extend_from_slice(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_a_clean_end_is_none() {
        let mut stream = Vec::new();
        write_frame(&mut stream, Kind::Cdp, br#"{"id":1}"#).unwrap();
        let browser = BrowserId::new();
        let notice = Notice::Target {
            browser,
            target: "ABC".into(),
        };
        write_notice(&mut stream, &notice).unwrap();
        let mut reader = stream.as_slice();
        let mut body = Vec::new();
        assert_eq!(read_frame(&mut reader, &mut body).unwrap(), Some(Kind::Cdp));
        assert_eq!(body, br#"{"id":1}"#);
        assert_eq!(
            read_frame(&mut reader, &mut body).unwrap(),
            Some(Kind::Notice)
        );
        assert_eq!(serde_json::from_slice::<Notice>(&body).unwrap(), notice);
        assert_eq!(read_frame(&mut reader, &mut body).unwrap(), None);
    }

    #[test]
    fn reports_round_trip() {
        let report = Report::Connected {
            browsers: vec![BrowserId::new()],
        };
        let mut stream = Vec::new();
        write_report(&mut stream, &report).unwrap();
        let mut body = Vec::new();
        assert_eq!(
            read_frame(&mut stream.as_slice(), &mut body).unwrap(),
            Some(Kind::Report)
        );
        assert_eq!(serde_json::from_slice::<Report>(&body).unwrap(), report);
        assert_eq!(
            serde_json::to_string(&Notice::Reports).unwrap(),
            r#"{"notice":"reports"}"#
        );
    }

    #[test]
    fn a_cut_or_unknown_frame_is_an_error() {
        let mut stream = Vec::new();
        write_frame(&mut stream, Kind::Cdp, b"abcdef").unwrap();
        let mut cut = &stream[..stream.len() - 2];
        assert!(read_frame(&mut cut, &mut Vec::new()).is_err());
        let mut unknown = stream.clone();
        unknown[4] = 9;
        assert!(read_frame(&mut unknown.as_slice(), &mut Vec::new()).is_err());
        let mut empty = [0u8, 0, 0, 0, 0].as_slice();
        assert!(read_frame(&mut empty, &mut Vec::new()).is_err());
    }

    #[test]
    fn a_frame_splits_off_only_once_whole() {
        let mut stream = Vec::new();
        write_frame(&mut stream, Kind::Cdp, b"abc").unwrap();
        write_frame(&mut stream, Kind::Notice, b"{}").unwrap();
        assert!(split_frame(&stream[..4]).unwrap().is_none());
        assert!(split_frame(&stream[..7]).unwrap().is_none());
        let (kind, body, used) = split_frame(&stream).unwrap().unwrap();
        assert_eq!((kind, body, used), (Kind::Cdp, &b"abc"[..], 8));
        let (kind, body, _) = split_frame(&stream[used..]).unwrap().unwrap();
        assert_eq!((kind, body), (Kind::Notice, &b"{}"[..]));
        assert!(split_frame(&[0, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn pipe_bytes_split_into_whole_messages_however_they_arrive() {
        let mut messages = PipeMessages::default();
        let mut seen = Vec::new();
        for chunk in [&b"{\"a\""[..], b":1}\0{\"b\":2}\0{\"c", b"\":3}", b"\0"] {
            messages.push(chunk, |message| seen.push(message.to_vec()));
        }
        assert_eq!(
            seen,
            [&b"{\"a\":1}"[..], b"{\"b\":2}", b"{\"c\":3}"].map(<[u8]>::to_vec)
        );
    }

    #[test]
    fn an_oversized_pipe_message_is_dropped_and_the_next_is_whole() {
        let mut messages = PipeMessages::default();
        let mut seen = Vec::new();
        let huge = vec![b'x'; MAX_FRAME];
        messages.push(&huge, |message| seen.push(message.len()));
        messages.push(b"tail\0{}\0", |message| seen.push(message.len()));
        assert_eq!(seen, [2]);
    }
}
