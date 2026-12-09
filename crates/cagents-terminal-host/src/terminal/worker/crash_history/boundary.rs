//! Whether the parser is idle between sequences, tracked from the bytes it
//! has consumed. A checkpoint formats the screen, which cannot carry a
//! half-read escape sequence or character, so it waits for an idle parser.
//!
//! This follows the DEC ANSI state machine closely enough to be
//! conservative: it reports idle only after a sequence or character ends.

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum State {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    /// OSC ends at BEL or ST.
    Osc,
    /// DCS, SOS, PM and APC end at ST.
    String,
}

const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;

#[derive(Default)]
pub(super) struct Boundary {
    state: State,
    /// Continuation bytes the last UTF-8 character still needs.
    pending: usize,
}

impl Boundary {
    pub(super) fn idle(&self) -> bool {
        self.state == State::Ground && self.pending == 0
    }

    pub(super) fn advance(&mut self, bytes: &[u8]) {
        let mut index = 0;
        while index < bytes.len() {
            match self.state {
                State::Ground => {
                    let rest = &bytes[index..];
                    match memchr::memchr(ESC, rest) {
                        Some(escape) => {
                            self.state = State::Escape;
                            self.pending = 0;
                            index += escape + 1;
                        }
                        None => {
                            self.pending = utf8_pending(rest, self.pending);
                            return;
                        }
                    }
                }
                State::Osc | State::String => {
                    let rest = &bytes[index..];
                    let Some(found) = memchr::memchr3(ESC, BEL, CAN, rest)
                        .into_iter()
                        .chain(memchr::memchr(SUB, rest))
                        .min()
                    else {
                        return;
                    };
                    index += found + 1;
                    self.state = match rest[found] {
                        ESC => State::Escape,
                        BEL if self.state == State::Osc => State::Ground,
                        BEL => self.state,
                        _ => State::Ground,
                    };
                }
                state => {
                    let byte = bytes[index];
                    index += 1;
                    self.state = match (state, byte) {
                        (_, CAN | SUB) => State::Ground,
                        (_, ESC) => State::Escape,
                        // Other C0 controls execute without ending a sequence.
                        (_, 0x00..=0x1f | 0x7f) => state,
                        (State::Escape, b'[') => State::Csi,
                        (State::Escape, b']') => State::Osc,
                        (State::Escape, b'P' | b'X' | b'^' | b'_') => State::String,
                        (State::Escape | State::EscapeIntermediate, 0x20..=0x2f) => {
                            State::EscapeIntermediate
                        }
                        (State::Escape | State::EscapeIntermediate, _) => State::Ground,
                        (State::Csi, 0x40..=0x7e) => State::Ground,
                        (state, _) => state,
                    };
                }
            }
        }
    }
}

/// Continuation bytes still missing after `bytes`, which follow a character
/// that was missing `previous` of them.
fn utf8_pending(bytes: &[u8], previous: usize) -> usize {
    for (back, &byte) in bytes.iter().rev().take(4).enumerate() {
        if byte & 0xc0 == 0x80 {
            continue;
        }
        let width: usize = match byte {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        };
        return width.saturating_sub(back + 1);
    }
    if bytes.len() < 4 {
        previous.saturating_sub(bytes.len())
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_after(chunks: &[&[u8]]) -> bool {
        let mut boundary = Boundary::default();
        for chunk in chunks {
            boundary.advance(chunk);
        }
        boundary.idle()
    }

    #[test]
    fn reports_idle_only_between_sequences_and_characters() {
        assert!(idle_after(&[b"plain text\r\n"]));
        assert!(idle_after(&[b"\x1b[31mred\x1b[0m"]));
        assert!(!idle_after(&[b"\x1b[?10"]));
        assert!(idle_after(&[b"\x1b[?10", b"49h"]));
        assert!(!idle_after(&[b"\x1b"]));
        assert!(!idle_after(&[b"\x1b("]));
        assert!(idle_after(&[b"\x1b(B"]));
        assert!(!idle_after(&[b"\x1b]0;title"]));
        assert!(idle_after(&[b"\x1b]0;title\x07"]));
        assert!(!idle_after(&[b"\x1b]0;title\x1b"]));
        assert!(idle_after(&[b"\x1b]0;title\x1b", b"\\"]));
        // BEL does not end an APC payload, and a payload can span reads.
        assert!(!idle_after(&[b"\x1b_Gf=100;AAAA\x07BBBB", b"CCCC"]));
        assert!(idle_after(&[b"\x1b_Gf=100;AAAA", b"\x1b\\"]));
        assert!(idle_after(&[b"\x1bP1$r\x1b\\x"]));
        assert!(idle_after(&[b"\x1b[12\x18"]));
        // A C0 control inside CSI executes and the sequence continues.
        assert!(!idle_after(&[b"\x1b[1\n"]));
    }

    #[test]
    fn waits_for_a_split_utf8_character() {
        assert!(!idle_after(&["界".as_bytes()[..1].as_ref()]));
        assert!(!idle_after(&[
            &"界".as_bytes()[..1],
            &"界".as_bytes()[1..2]
        ]));
        assert!(idle_after(&[&"界".as_bytes()[..1], &"界".as_bytes()[1..]]));
        assert!(idle_after(&[&"界".as_bytes()[..2], &"界".as_bytes()[2..]]));
        assert!(!idle_after(&["a😀".as_bytes()[..3].as_ref()]));
        assert!(idle_after(&["a😀b".as_bytes()]));
    }
}
