//! What the window's program has copied, so that it can be pasted when that program is gone.
//!
//! The compositor asks whoever copied something for it at every paste. So the keeper asks
//! first, as soon as something is copied, and answers for a program that has ended.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsFd, AsRawFd, OwnedFd, RawFd},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    protocol::{Interface as I, event as ev},
    proxy::{Proxy, Up, log},
    wire::{self, Message},
};

/// More than this of one kind is gone with the program, like everything copied is elsewhere.
const LARGEST: usize = 16 << 20;
/// How long a program may take to hand over what it copied.
const PATIENCE: Duration = Duration::from_secs(10);
/// A program that ends closes its pipes too. What ended this shortly before may be a half.
const DOUBT: Duration = Duration::from_millis(50);

/// Something a program offers to paste or to drop. Sources go by the compositor's number.
#[derive(Debug, Default)]
struct Source {
    kinds: Vec<String>,
    selected: bool,
    dragged: bool,
}

/// One kind of what was copied.
#[derive(Debug)]
struct Copy {
    source: u32,
    kind: String,
    begun: Instant,
    /// Where the rest comes from.
    pipe: Option<File>,
    data: Arc<Vec<u8>>,
    ended: Option<Instant>,
}

/// A paste that is being answered.
#[derive(Debug)]
struct Answer {
    pipe: File,
    data: Arc<Vec<u8>>,
    sent: usize,
}

#[derive(Debug, Default)]
pub(crate) struct Sources {
    sources: HashMap<u32, Source>,
    copies: Vec<Copy>,
    answers: Vec<Answer>,
}

impl Sources {
    pub fn offer(&mut self, source: u32, kind: String) {
        self.sources.entry(source).or_default().kinds.push(kind);
    }

    pub fn drag(&mut self, source: u32) {
        self.sources.entry(source).or_default().dragged = true;
    }

    pub fn dropped(&mut self, source: u32) {
        if let Some(source) = self.sources.get_mut(&source) {
            source.dragged = false;
        }
    }

    /// Something else was copied since, or the drag came to nothing.
    pub fn cancelled(&mut self, source: u32) {
        self.copies.retain(|copy| copy.source != source);
        if let Some(source) = self.sources.get_mut(&source) {
            source.selected = false;
            source.dragged = false;
        }
    }

    pub fn forget(&mut self, source: u32) {
        self.copies.retain(|copy| copy.source != source);
        self.sources.remove(&source);
    }

    /// Whether a drag from the window or the fetching of a copy is under way.
    pub fn busy(&self) -> bool {
        self.copies.iter().any(|copy| copy.pipe.is_some())
            || self.sources.values().any(|source| source.dragged)
    }

    /// Whether a paste of this can be answered without its program.
    pub fn serves(&self, source: u32) -> bool {
        self.sources.get(&source).is_some_and(|s| s.selected)
            && self
                .copies
                .iter()
                .any(|copy| copy.source == source && copy.ended.is_some())
    }

    /// The program is gone; `alive` if only its part in the window is over. What it hadn't
    /// handed over by then never comes.
    pub fn abandoned(&mut self, alive: bool) {
        self.copies.retain(|copy| {
            copy.ended
                .is_some_and(|ended| alive || ended.elapsed() >= DOUBT)
        });
    }

    pub fn waits_for(&self) -> impl Iterator<Item = (RawFd, bool, bool)> + '_ {
        let copies = self.copies.iter().filter_map(|copy| copy.pipe.as_ref());
        copies.map(|pipe| (pipe.as_raw_fd(), true, false)).chain(
            self.answers
                .iter()
                .map(|a| (a.pipe.as_raw_fd(), false, true)),
        )
    }

    /// Takes and gives as much as goes without waiting.
    pub fn turn(&mut self) {
        let mut chunk = vec![
            0;
            if self.copies.iter().any(|c| c.pipe.is_some()) {
                65536
            } else {
                0
            }
        ];
        self.copies.retain_mut(|copy| copy.read(&mut chunk));
        self.answers.retain_mut(Answer::write);
    }

    /// Answers a paste from memory. Without an answer the pipe closes: nothing to paste.
    fn answer(&mut self, source: u32, kind: &str, pipe: OwnedFd) -> io::Result<()> {
        let copy = self
            .copies
            .iter()
            .find(|copy| copy.source == source && copy.kind == kind && copy.ended.is_some());
        if let Some(copy) = copy {
            wire::never_wait(pipe.as_fd())?;
            let mut answer = Answer {
                pipe: File::from(pipe),
                data: Arc::clone(&copy.data),
                sent: 0,
            };
            if answer.write() {
                self.answers.push(answer);
            }
        }
        Ok(())
    }

    /// What was copied is now this. Returns each kind with the pipe the program writes it to.
    fn select(&mut self, id: u32) -> io::Result<Vec<(String, OwnedFd)>> {
        let Some(source) = self.sources.get_mut(&id) else {
            return Ok(Vec::new());
        };
        source.selected = true;
        let mut asked = Vec::new();
        for kind in &source.kinds {
            let (from, to) = io::pipe()?;
            wire::never_wait(from.as_fd())?;
            self.copies.push(Copy {
                source: id,
                kind: kind.clone(),
                begun: Instant::now(),
                pipe: Some(File::from(OwnedFd::from(from))),
                data: Arc::default(),
                ended: None,
            });
            asked.push((kind.clone(), OwnedFd::from(to)));
        }
        Ok(asked)
    }
}

impl Copy {
    /// False: there won't be a whole one.
    fn read(&mut self, chunk: &mut [u8]) -> bool {
        let Some(pipe) = &mut self.pipe else {
            return true;
        };
        let data = Arc::make_mut(&mut self.data);
        loop {
            match pipe.read(chunk) {
                Ok(0) => {
                    self.pipe = None;
                    self.ended = Some(Instant::now());
                    return true;
                }
                Ok(count) if data.len() + count > LARGEST => return false,
                Ok(count) => data.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return self.begun.elapsed() < PATIENCE;
                }
                Err(_) => return false,
            }
        }
    }
}

impl Answer {
    /// False: done, or nobody reads it any more.
    fn write(&mut self) -> bool {
        while self.sent < self.data.len() {
            match self.pipe.write(&self.data[self.sent..]) {
                Ok(count) => self.sent += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return error.kind() == io::ErrorKind::WouldBlock,
            }
        }
        false
    }
}

impl Proxy {
    /// Asks a program for what it has just copied. `source` is its own number.
    pub(crate) fn keep_selection(&mut self, id: u32, source: u32) {
        let Some(up) = self.up_of(id, source) else {
            return;
        };
        let send = match self.ups[&up].face {
            I::WlDataSource => ev::wl_data_source::send,
            _ => ev::zwp_primary_selection_source_v1::send,
        };
        match self.sources.select(up) {
            Ok(asked) => {
                for (kind, pipe) in asked {
                    self.say(id, Message::new(source, send).text(&kind).fd(pipe));
                }
            }
            Err(error) => log(format_args!(
                "what was copied is gone with its program: {error}"
            )),
        }
    }

    /// Something said to a program that no longer has the window.
    pub(crate) fn answer_for_the_last_owner(
        &mut self,
        up: &Up,
        mut message: Message,
    ) -> io::Result<()> {
        match (up.face, message.opcode) {
            (I::WlDataSource, ev::wl_data_source::send)
            | (I::ZwpPrimarySelectionSourceV1, ev::zwp_primary_selection_source_v1::send) => {
                if let (Some(kind), Some(pipe)) = (message.read_text(0), message.fds.pop()) {
                    self.sources.answer(message.object, &kind, pipe)?;
                }
            }
            (I::WlDataSource, ev::wl_data_source::cancelled)
            | (I::ZwpPrimarySelectionSourceV1, ev::zwp_primary_selection_source_v1::cancelled) => {
                self.tear_down(vec![message.object])
            }
            _ => {}
        }
        Ok(())
    }
}
