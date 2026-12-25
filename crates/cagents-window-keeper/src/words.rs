//! What the keeper and a window's program say to each other: JSON objects, one per line,
//! sometimes with descriptors.

use std::{
    collections::VecDeque,
    io,
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
};

use cagents_os::window_words::MOST_BYTES;
use serde_json::{Map, Value};

use crate::wire;

pub(crate) struct Words {
    stream: UnixStream,
    input: Vec<u8>,
    /// Up to here there is no end of a line.
    seen: usize,
    fds: VecDeque<OwnedFd>,
    output: VecDeque<(Vec<u8>, Vec<OwnedFd>)>,
    sent: usize,
    ended: bool,
}

/// One line, with the descriptors it says come with it.
pub(crate) type Word = (Map<String, Value>, Vec<OwnedFd>);

impl Words {
    pub fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            input: Vec::new(),
            seen: 0,
            fds: VecDeque::new(),
            output: VecDeque::new(),
            sent: 0,
            ended: false,
        })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    /// Whether the other side is gone, so that there is nothing left to wait for.
    pub fn ended(&self) -> bool {
        self.ended
    }

    pub fn has_more_to_say(&self) -> bool {
        !self.output.is_empty()
    }

    /// The next thing said, or None for the moment. What isn't an object is skipped.
    pub fn hear(&mut self) -> Option<Word> {
        let mut chunk = [0; 16 * 1024];
        loop {
            let end = self.input[self.seen..]
                .iter()
                .position(|byte| *byte == b'\n');
            if let Some(end) = end.map(|end| self.seen + end) {
                let line: Vec<u8> = self.input.drain(..=end).collect();
                self.seen = 0;
                let Ok(Value::Object(mut word)) = serde_json::from_slice(&line) else {
                    continue;
                };
                // Those of the next line may be here already.
                let count = word
                    .remove("descriptors")
                    .and_then(|count| usize::try_from(count.as_u64()?).ok())
                    .unwrap_or(0)
                    .min(self.fds.len());
                return Some((word, self.fds.drain(..count).collect()));
            }
            self.seen = self.input.len();
            if self.ended {
                return None;
            }
            match wire::receive(&self.stream, &mut chunk, &mut self.fds) {
                Ok(count) if count > 0 && self.input.len() <= MOST_BYTES => {
                    self.input.extend_from_slice(&chunk[..count]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return None,
                _ => self.ended = true,
            }
        }
    }

    pub fn say(&mut self, word: &Value, fds: Vec<OwnedFd>) {
        let mut line = word.to_string().into_bytes();
        line.push(b'\n');
        self.output.push_back((line, fds));
        self.flush();
    }

    pub fn flush(&mut self) {
        while let Some((line, fds)) = self.output.front_mut() {
            let raw: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
            match wire::send(&self.stream, &line[self.sent..], &raw) {
                Ok(count) => {
                    fds.clear();
                    self.sent += count;
                    if self.sent == line.len() {
                        self.sent = 0;
                        self.output.pop_front();
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    // Its end is noticed where it is read.
                    self.output.clear();
                    self.sent = 0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn descriptors_come_with_the_line_that_counts_them() {
        let (here, there) = UnixStream::pair().unwrap();
        let mut window = Words::new(here).unwrap();
        let mut keeper = Words::new(there).unwrap();
        let end: OwnedFd = UnixStream::pair().unwrap().0.into();
        window.say(&json!({"closing": true}), Vec::new());
        window.say(&json!({"gone": {}, "descriptors": 1}), vec![end]);
        window.say(&json!({"closing": true, "descriptors": 3}), Vec::new());

        let heard: Vec<_> = std::iter::from_fn(|| keeper.hear())
            .map(|(word, fds)| (word.contains_key("gone"), fds.len()))
            .collect();
        assert_eq!(heard, [(false, 0), (true, 1), (false, 0)]);
        assert!(!keeper.ended());
    }
}
