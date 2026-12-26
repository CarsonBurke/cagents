//! What became of everything typed into a terminal, kept beside its holder's
//! record for the daemon that takes the terminal up after this one.
//!
//! A view, or a command that types, is a *writer*. It numbers what it sends
//! and keeps each input until it hears that it is settled: written to the
//! program, or dropped for good, as Ctrl+C drops what waits before it. When
//! its connection ends, however it ends, it sends again what it still keeps,
//! and the ledger tells what the program already has from what it hasn't. So
//! an input arrives once whether the daemon left in good order or was killed.
//!
//! The holder can't count for it: the daemon writes to the PTY itself. The
//! ledger is therefore written around each write, once before it and once
//! after, by `pwrite` within one page, which the death of this process can't
//! split. That leaves one case open, a daemon killed during the write itself:
//! the program may have those bytes or not. They are never written again, and
//! the writer is told ([`Known::uncertain`]). A key that is missing is seen
//! and typed again, while a second Enter can answer the next question or run
//! a command twice, and the second half of a paste would be one of its own.
//! A framed paste is still closed, since the program would otherwise take
//! every later key for more of it.

use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions, Permissions},
    io,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use uuid::Uuid;

use crate::terminal::{TerminalSendError, holder, typing::Known};

/// How far a writer's numbers may run ahead of the oldest one that isn't
/// settled. More than the commands a terminal accepts at once.
const WINDOW: u64 = 2048;
const WINDOW_WORDS: usize = (WINDOW / 64) as usize;
const WRITERS: usize = 64;
/// Inputs of one writer that can be part written at once: one the program
/// hasn't read to its end, the interrupt that overtook it, and as many again
/// that an earlier daemon left.
const FRONTS: usize = 4;
/// No writer gets near it, and counting on from it can't overflow.
const HIGHEST: u64 = 1 << 48;
const SLOT: usize = 512;
const LENGTH: u64 = (SLOT * (WRITERS + 1)) as u64;
const MAGIC: [u8; 8] = *b"cgtyped1";

/// Whose input this is, which, and for what.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputNumber {
    /// The [execution](Ledger::execution) it was typed for, if for one alone.
    pub execution: Option<Uuid>,
    pub writer: Uuid,
    pub number: u64,
    /// The one before it that the writer still keeps, 0 for none.
    pub after: u64,
    /// The lowest number the writer still keeps. It will never send a lower
    /// one again.
    pub first: u64,
}

impl InputNumber {
    fn is_valid(self) -> bool {
        !self.writer.is_nil()
            && (1..=HIGHEST).contains(&self.number)
            && self.after < self.number
            && self.first <= HIGHEST
    }
}

/// The right to type one input. By default it is for input without a number,
/// which nobody would send again.
#[derive(Debug, Default)]
#[must_use = "its number is settled with nothing typed"]
pub struct InputClaim<'a> {
    pub(super) typed: Option<Arc<Typed>>,
    /// Nobody else claims a number before this one is on its way or refused.
    /// A writer has two connections for a moment, and what one of them hears
    /// is taken must not be overtaken by what it sends next.
    _order: Option<MutexGuard<'a, ()>>,
}

/// What a terminal makes of a number.
#[derive(Debug)]
pub enum Claimed<'a> {
    New(InputClaim<'a>),
    /// Written, dropped or on its way to the program.
    Taken,
    /// The input it follows isn't here, or nothing is known of its writer,
    /// which has to meet this terminal again.
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Between,
    Writing,
    /// An earlier daemon died while it wrote.
    Torn,
}

/// An input that is part written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Front {
    number: u64,
    /// Its encoded length, as far as it was encoded.
    total: u64,
    written: u64,
    stage: Stage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Writer {
    id: Uuid,
    /// An input of it was taken. Until then this says nothing: a daemon that
    /// lost its record may have made it when it was met.
    typed: bool,
    used: u64,
    through: u64,
    /// Settled numbers beyond `through`, by `number % WINDOW`.
    later: [u64; WINDOW_WORDS],
    uncertain: u64,
    fronts: [Option<Front>; FRONTS],
    /// Accepted by this daemon and not settled.
    pending: BTreeSet<u64>,
}

impl Writer {
    fn new(id: Uuid, through: u64) -> Self {
        Self {
            id,
            typed: false,
            used: 0,
            through,
            later: [0; WINDOW_WORDS],
            uncertain: 0,
            fronts: [None; FRONTS],
            pending: BTreeSet::new(),
        }
    }

    fn bit(number: u64) -> (usize, u64) {
        let index = number % WINDOW;
        ((index / 64) as usize, 1 << (index % 64))
    }

    fn is_settled(&self, number: u64) -> bool {
        let (word, bit) = Self::bit(number);
        number <= self.through || number <= self.through + WINDOW && self.later[word] & bit != 0
    }

    /// Whether this one needn't come any more.
    fn has(&self, number: u64) -> bool {
        self.is_settled(number) || self.pending.contains(&number)
    }

    /// Takes the settled numbers that follow `through` into it.
    fn advance(&mut self) {
        loop {
            let (word, bit) = Self::bit(self.through + 1);
            if self.later[word] & bit == 0 {
                return;
            }
            self.later[word] &= !bit;
            self.through += 1;
        }
    }

    /// The writer sends nothing below `first` any more.
    fn forget_below(&mut self, first: u64) {
        let through = first.saturating_sub(1);
        if through <= self.through {
            return;
        }
        if through - self.through >= WINDOW {
            self.later = [0; WINDOW_WORDS];
        } else {
            for number in self.through + 1..=through {
                let (word, bit) = Self::bit(number);
                self.later[word] &= !bit;
            }
        }
        self.through = through;
        self.advance();
        self.drop_settled_fronts();
    }

    /// Whether that is new.
    fn mark_settled(&mut self, number: u64) -> bool {
        let new = !self.is_settled(number) && number <= self.through + WINDOW;
        if new {
            let (word, bit) = Self::bit(number);
            self.later[word] |= bit;
        }
        new
    }

    fn settle(&mut self, number: u64) {
        self.pending.remove(&number);
        self.mark_settled(number);
        self.advance();
        self.drop_settled_fronts();
    }

    /// An interrupt drops what was typed before it, also what was turned away
    /// and would come again. The program still gets the rest of what it has
    /// the start of. Returns whether there was anything to drop.
    fn overtake(&mut self, interrupt: u64) -> bool {
        let mut dropped = false;
        for number in self.through + 1..interrupt.min(self.through + WINDOW) {
            if !self.pending.contains(&number) && self.front(number).is_none() {
                dropped |= self.mark_settled(number);
            }
        }
        self.advance();
        dropped
    }

    fn drop_settled_fronts(&mut self) {
        for index in 0..FRONTS {
            if self.fronts[index].is_some_and(|front| self.is_settled(front.number)) {
                self.fronts[index] = None;
            }
        }
    }

    fn front(&self, number: u64) -> Option<Front> {
        self.fronts
            .iter()
            .flatten()
            .find(|front| front.number == number)
            .copied()
    }

    fn set_front(&mut self, front: Front) {
        let known = |known: &Option<Front>| known.map(|known| known.number);
        let place = self
            .fronts
            .iter()
            .position(|place| known(place) == Some(front.number))
            // An empty place, or that of the oldest one, which a writer that
            // sends all it keeps again has long settled.
            .or_else(|| (0..FRONTS).min_by_key(|index| known(&self.fronts[*index])));
        if let Some(place) = place {
            self.fronts[place] = Some(front);
        }
    }

    fn known(&self) -> Known {
        Known {
            before: self.typed,
            through: self.through,
            uncertain: self.uncertain,
        }
    }

    fn encode(&self) -> [u8; SLOT] {
        let mut slot = Encoder::new();
        slot.bytes(self.id.as_bytes());
        slot.number(self.typed.into());
        slot.number(self.used);
        slot.number(self.through);
        slot.number(self.uncertain);
        for front in self.fronts {
            let front = front.unwrap_or(Front {
                number: 0,
                total: 0,
                written: 0,
                stage: Stage::Between,
            });
            slot.number(front.number);
            slot.number(front.total);
            slot.number(front.written);
            slot.number(match front.stage {
                Stage::Between => 0,
                Stage::Writing => 1,
                Stage::Torn => 2,
            });
        }
        for word in self.later {
            slot.number(word);
        }
        slot.finish()
    }

    fn decode(slot: &[u8]) -> Option<Self> {
        let mut slot = Decoder::check(slot)?;
        let id = Uuid::from_bytes(slot.bytes());
        if id.is_nil() {
            return None;
        }
        let mut writer = Self::new(id, 0);
        writer.typed = slot.number() != 0;
        writer.used = slot.number();
        writer.through = slot.number();
        writer.uncertain = slot.number();
        for index in 0..FRONTS {
            let front = Front {
                number: slot.number(),
                total: slot.number(),
                written: slot.number(),
                stage: match slot.number() {
                    0 => Stage::Between,
                    _ => Stage::Torn,
                },
            };
            if front.number == 0 {
                continue;
            }
            if front.stage == Stage::Torn {
                writer.uncertain = writer.uncertain.max(front.number);
            }
            writer.fronts[index] = Some(front);
        }
        for word in &mut writer.later {
            *word = slot.number();
        }
        Some(writer)
    }
}

/// Fixed fields, little-endian, with their hash behind them.
struct Encoder {
    slot: [u8; SLOT],
    at: usize,
}

const HASHED: usize = SLOT - 8;

fn hash(bytes: &[u8]) -> [u8; 8] {
    // FNV-1a. It tells an unwritten or foreign slot from one of ours.
    bytes
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        })
        .to_le_bytes()
}

impl Encoder {
    fn new() -> Self {
        Self {
            slot: [0; SLOT],
            at: 0,
        }
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.slot[self.at..self.at + bytes.len()].copy_from_slice(bytes);
        self.at += bytes.len();
    }

    fn number(&mut self, number: u64) {
        self.bytes(&number.to_le_bytes());
    }

    fn finish(mut self) -> [u8; SLOT] {
        debug_assert!(self.at <= HASHED);
        let hash = hash(&self.slot[..HASHED]);
        self.slot[HASHED..].copy_from_slice(&hash);
        self.slot
    }
}

struct Decoder<'a>(&'a [u8]);

impl<'a> Decoder<'a> {
    fn check(slot: &'a [u8]) -> Option<Self> {
        let (fields, stored) = slot.split_at_checked(HASHED)?;
        (stored == hash(fields)).then_some(Self(fields))
    }

    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let (bytes, rest) = self.0.split_first_chunk().expect("a slot holds its fields");
        self.0 = rest;
        *bytes
    }

    fn number(&mut self) -> u64 {
        u64::from_le_bytes(self.bytes())
    }
}

#[derive(Debug)]
struct Storage {
    file: File,
    path: PathBuf,
}

#[derive(Debug)]
struct State {
    storage: Option<Storage>,
    writers: Vec<Writer>,
    used: u64,
    /// This daemon is letting the terminal go. It takes nothing more, and
    /// what it drops from here on is neither written nor canceled.
    frozen: bool,
}

impl State {
    fn position(&self, writer: Uuid) -> Option<usize> {
        self.writers.iter().position(|known| known.id == writer)
    }

    /// Finds the writer, or gives it the slot of the one that wrote longest
    /// ago and has nothing on its way.
    fn position_or_new(&mut self, writer: Uuid, first: u64) -> Option<usize> {
        if let Some(index) = self.position(writer) {
            return Some(index);
        }
        let new = Writer::new(writer, first.saturating_sub(1));
        if self.writers.len() < WRITERS {
            self.writers.push(new);
            return Some(self.writers.len() - 1);
        }
        let (index, oldest) = self
            .writers
            .iter_mut()
            .enumerate()
            .filter(|(_, known)| known.pending.is_empty())
            .min_by_key(|(_, known)| known.used)?;
        *oldest = new;
        Some(index)
    }

    fn use_now(&mut self, index: usize) {
        self.used += 1;
        self.writers[index].used = self.used;
    }

    fn store(&mut self, index: usize) {
        let Some(storage) = &self.storage else {
            return;
        };
        let offset = (SLOT * (index + 1)) as u64;
        if let Err(error) = storage
            .file
            .write_all_at(&self.writers[index].encode(), offset)
        {
            // What it says from here on would be wrong, which is worse than
            // knowing nothing.
            tracing::warn!(%error, "What was typed into a terminal is no longer recorded");
            let _ = std::fs::remove_file(&storage.path);
            self.storage = None;
        }
    }
}

#[derive(Debug)]
pub(super) struct Ledger {
    /// Names what the terminal runs. Input meant for another execution is
    /// never written to it.
    execution: Uuid,
    /// Held from the claim of an input until it is on its way.
    order: Mutex<()>,
    state: Mutex<State>,
}

impl Ledger {
    /// For a terminal that ends with this daemon.
    pub(super) fn memory(execution: Uuid) -> Arc<Self> {
        Arc::new(Self {
            execution,
            order: Mutex::default(),
            state: Mutex::new(State {
                storage: None,
                writers: Vec::new(),
                used: 0,
                frozen: false,
            }),
        })
    }

    /// Goes on with what an earlier daemon recorded for this execution of
    /// what `holder` holds. Only the terminal's one owner may call this.
    pub(super) fn open(path: &Path, holder: Uuid, execution: Uuid) -> Arc<Self> {
        let ledger = Self::memory(execution);
        let header = header(holder, execution);
        let opened = match read(path, &header) {
            Ok(Some((file, writers))) => Ok((file, writers)),
            Ok(None) => create(path, &header).map(|file| (file, Vec::new())),
            Err(error) => {
                tracing::debug!(%error, "Started a new record of what is typed into a terminal");
                create(path, &header).map(|file| (file, Vec::new()))
            }
        };
        match opened {
            Ok((file, writers)) => {
                let mut state = ledger.state();
                state.used = writers.iter().map(|known| known.used).max().unwrap_or(0);
                state.writers = writers;
                state.storage = Some(Storage {
                    file,
                    path: path.to_owned(),
                });
            }
            Err(error) => {
                tracing::warn!(%error, "What is typed into a terminal can't be recorded");
            }
        }
        ledger
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn execution(&self) -> Uuid {
        self.execution
    }

    /// Meets a writer, before it sends or sends again.
    pub(super) fn begin(&self, writer: Uuid, first: u64) -> Result<Known, TerminalSendError> {
        if writer.is_nil() || first > HIGHEST {
            return Err(TerminalSendError::Full);
        }
        let mut state = self.state();
        if state.frozen {
            return Err(TerminalSendError::Closed);
        }
        let index = state
            .position_or_new(writer, first)
            .ok_or(TerminalSendError::Full)?;
        state.use_now(index);
        state.writers[index].forget_below(first);
        state.store(index);
        Ok(state.writers[index].known())
    }

    pub(super) fn known(&self, writer: Uuid) -> Known {
        let state = self.state();
        state
            .position(writer)
            .map_or_else(Known::default, |index| state.writers[index].known())
    }

    pub(super) fn claim(
        self: &Arc<Self>,
        input: InputNumber,
    ) -> Result<Claimed<'_>, TerminalSendError> {
        if input
            .execution
            .is_some_and(|execution| execution != self.execution)
        {
            return Err(TerminalSendError::Closed);
        }
        if !input.is_valid() {
            return Err(TerminalSendError::Full);
        }
        let order = self.order.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.state();
        // The next daemon may have the file by now.
        if state.frozen {
            return Err(TerminalSendError::Closed);
        }
        // One that made room for others has to be met again: what it was told
        // of its earlier input is all that is left of that.
        let Some(index) = state.position(input.writer) else {
            return Ok(Claimed::Missing);
        };
        state.use_now(index);
        let writer = &mut state.writers[index];
        writer.forget_below(input.first.min(input.number));
        if writer.has(input.number) {
            return Ok(Claimed::Taken);
        }
        if input.number > writer.through + WINDOW {
            return Err(TerminalSendError::Full);
        }
        if !writer.has(input.after) {
            return Ok(Claimed::Missing);
        }
        writer.pending.insert(input.number);
        // From here on its record counts. What else changed is stored before
        // it is written.
        if !std::mem::replace(&mut writer.typed, true) {
            state.store(index);
        }
        Ok(Claimed::New(InputClaim {
            typed: Some(Arc::new(Typed {
                ledger: Arc::clone(self),
                writer: input.writer,
                number: input.number,
                encoded: AtomicU64::new(0),
                refused: AtomicBool::new(false),
            })),
            _order: Some(order),
        }))
    }

    /// Leaves everything not yet written to the next daemon.
    pub(super) fn freeze(&self) {
        self.state().frozen = true;
    }

    /// The terminal stays with this daemon after all.
    pub(super) fn thaw(&self) {
        self.state().frozen = false;
    }

    fn change(&self, writer: Uuid, change: impl FnOnce(&mut Writer) -> bool) {
        let mut state = self.state();
        if let Some(index) = state.position(writer)
            && change(&mut state.writers[index])
        {
            state.store(index);
        }
    }
}

/// How much of an encoded frame the program still has to get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owed {
    /// All but this many bytes at its start.
    From(usize),
    /// At most this many bytes at its end, and those only to close a frame it
    /// has the start of.
    End(usize),
}

/// One input on its way to the program. It is settled when the last owner of
/// its command or bytes lets go of it.
#[derive(Debug)]
pub(super) struct Typed {
    ledger: Arc<Ledger>,
    writer: Uuid,
    number: u64,
    /// The bytes encoded for it so far.
    encoded: AtomicU64,
    refused: AtomicBool,
}

impl Typed {
    /// It was turned away before anything came of it, so its number is free.
    pub(super) fn refuse(&self) {
        self.refused.store(true, Ordering::Release);
    }

    /// Notes `length` more encoded bytes and returns how many came before.
    pub(super) fn encoded(&self, length: usize) -> u64 {
        self.encoded.fetch_add(length as u64, Ordering::Relaxed)
    }

    /// It is an interrupt that is on its way, and drops what was typed before.
    /// The program can have it already, so the next daemon must know of that
    /// even if this one gets no further.
    pub(super) fn overtake(&self) {
        let mut state = self.ledger.state();
        if let Some(index) = state.position(self.writer)
            && state.writers[index].overtake(self.number)
            // The next daemon may have the file by now, and hears of it from
            // the writer.
            && !state.frozen
        {
            state.store(index);
        }
    }

    fn front(&self) -> Option<Front> {
        let state = self.ledger.state();
        let index = state.position(self.writer)?;
        state.writers[index].front(self.number)
    }

    /// An earlier daemon died writing it.
    pub(super) fn is_torn(&self) -> bool {
        self.front().is_some_and(|front| front.stage == Stage::Torn)
    }

    /// What an earlier daemon left of the bytes from `start` to `end`.
    pub(super) fn owed(&self, start: u64, end: u64) -> Owed {
        let Some(front) = self.front() else {
            return Owed::From(0);
        };
        let length = (end - start) as usize;
        match front.stage {
            Stage::Torn => Owed::End(length),
            _ if front.written <= start => Owed::From(0),
            _ if front.written >= end => Owed::From(length),
            _ if front.total == end => Owed::From((front.written - start) as usize),
            // Ctrl+C cut it short, or the program asked for another encoding
            // since. What is left of this one doesn't continue that one.
            _ => {
                self.ledger.change(self.writer, |writer| {
                    writer.uncertain = writer.uncertain.max(self.number);
                    true
                });
                Owed::End(front.total.saturating_sub(front.written) as usize)
            }
        }
    }

    fn progress(&self, written: u64, total: u64, stage: Stage) {
        self.ledger.change(self.writer, |writer| {
            if writer.is_settled(self.number) {
                return false;
            }
            writer.set_front(Front {
                number: self.number,
                total,
                written,
                stage,
            });
            true
        });
    }

    /// The write that is about to happen starts at `written`.
    pub(super) fn writing(&self, written: u64, total: u64) {
        self.progress(written, total, Stage::Writing);
    }

    /// The program has the bytes before `written`.
    pub(super) fn wrote(&self, written: u64, total: u64) {
        self.progress(written, total, Stage::Between);
    }
}

impl Drop for Typed {
    fn drop(&mut self) {
        let refused = self.refused.load(Ordering::Acquire);
        let mut state = self.ledger.state();
        // A worker that panics drops what it hasn't written.
        let left = state.frozen || std::thread::panicking();
        let Some(index) = state.position(self.writer) else {
            return;
        };
        if refused || left {
            state.writers[index].pending.remove(&self.number);
        } else {
            state.writers[index].settle(self.number);
            state.store(index);
        }
    }
}

fn header(holder: Uuid, execution: Uuid) -> [u8; SLOT] {
    let mut header = Encoder::new();
    header.bytes(&MAGIC);
    header.bytes(holder.as_bytes());
    header.bytes(execution.as_bytes());
    header.finish()
}

/// What the daemon before this one called the execution behind `socket`. Its
/// next worker takes the name over, since a view keeps its picture and its
/// input only for as long as the name stays.
pub(super) fn execution_behind(socket: &Path) -> Option<Uuid> {
    let record = holder::execution_record(socket).ok()??;
    let held = record.execution();
    let recorded = || -> io::Result<Option<Uuid>> {
        let mut stored = [0; SLOT];
        let Some(file) = open(&holder::typed(
            socket.parent().unwrap_or(Path::new("")),
            record.terminal,
        ))?
        else {
            return Ok(None);
        };
        file.read_exact_at(&mut stored, 0)?;
        let mut fields = Decoder::check(&stored).ok_or(io::ErrorKind::InvalidData)?;
        let same = fields.bytes::<8>() == MAGIC && Uuid::from_bytes(fields.bytes()) == held;
        Ok(same.then(|| Uuid::from_bytes(fields.bytes())))
    };
    // Without its ledger it gets the one name that every later daemon can
    // find without one.
    Some(recorded().ok().flatten().unwrap_or(held))
}

fn options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    options
}

fn open(path: &Path) -> io::Result<Option<File>> {
    let file = match options().open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != crate::daemon::current_uid()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
        || metadata.len() != LENGTH
    {
        return Err(io::Error::other("not a private ledger"));
    }
    Ok(Some(file))
}

fn read(path: &Path, header: &[u8; SLOT]) -> io::Result<Option<(File, Vec<Writer>)>> {
    let Some(file) = open(path)? else {
        return Ok(None);
    };
    let mut bytes = vec![0; LENGTH as usize];
    file.read_exact_at(&mut bytes, 0)?;
    let (stored, slots) = bytes.split_at(SLOT);
    if stored != header {
        return Err(io::Error::other("another execution's or version's ledger"));
    }
    // A slot's place is its writer's index, so an unreadable one keeps its
    // place under a name no writer has.
    let writers = slots
        .chunks_exact(SLOT)
        .take_while(|slot| slot.iter().any(|byte| *byte != 0))
        .map(|slot| Writer::decode(slot).unwrap_or_else(|| Writer::new(Uuid::nil(), 0)))
        .collect();
    Ok(Some((file, writers)))
}

fn create(path: &Path, header: &[u8; SLOT]) -> io::Result<File> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let file = options().create_new(true).mode(0o600).open(path)?;
    // The umask may have taken the owner's own access.
    file.set_permissions(Permissions::from_mode(0o600))?;
    // All of its space at once, so that no key ever waits for more.
    let mut bytes = vec![0; LENGTH as usize];
    bytes[..SLOT].copy_from_slice(header);
    file.write_all_at(&bytes, 0)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Terminal {
        directory: tempfile::TempDir,
        holder: Uuid,
        execution: Uuid,
    }

    impl Terminal {
        fn new() -> Self {
            Self {
                directory: crate::test_fixture::tempdir().unwrap(),
                holder: Uuid::new_v4(),
                execution: Uuid::new_v4(),
            }
        }

        fn path(&self) -> PathBuf {
            self.directory.path().join("ledger")
        }

        fn open(&self) -> Arc<Ledger> {
            Ledger::open(&self.path(), self.holder, self.execution)
        }
    }

    /// For whichever ledger it is given to.
    fn number(writer: Uuid, number: u64, first: u64) -> InputNumber {
        InputNumber {
            execution: None,
            writer,
            number,
            after: 0,
            first,
        }
    }

    fn take(ledger: &Arc<Ledger>, input: InputNumber) -> Arc<Typed> {
        match ledger.claim(input) {
            Ok(Claimed::New(claim)) => claim.typed.unwrap(),
            other => panic!("{input:?}: {other:?}"),
        }
    }

    fn is_taken(ledger: &Arc<Ledger>, input: InputNumber) -> bool {
        matches!(ledger.claim(input), Ok(Claimed::Taken))
    }

    fn is_missing(ledger: &Arc<Ledger>, input: InputNumber) -> bool {
        matches!(ledger.claim(input), Ok(Claimed::Missing))
    }

    fn refusal(ledger: &Arc<Ledger>, input: InputNumber) -> Option<TerminalSendError> {
        ledger.claim(input).err()
    }

    /// A ledger without a file that has met the writer it returns.
    fn met() -> (Arc<Ledger>, Uuid) {
        let (ledger, writer) = (Ledger::memory(Uuid::new_v4()), Uuid::new_v4());
        ledger.begin(writer, 1).unwrap();
        (ledger, writer)
    }

    #[test]
    fn an_input_is_new_once_however_its_daemon_ended() {
        let terminal = Terminal::new();
        let writer = Uuid::new_v4();
        let first = terminal.open();
        assert_eq!(first.begin(writer, 1), Ok(Known::default()));
        drop(take(&first, number(writer, 1, 1)));
        let waiting = take(&first, number(writer, 2, 1));
        assert!(is_taken(&first, number(writer, 1, 1)));
        assert!(is_taken(&first, number(writer, 2, 1)));
        // Killed: nothing runs on the way out.
        std::mem::forget(waiting);

        let second = terminal.open();
        assert_eq!(
            second.begin(writer, 1),
            Ok(Known {
                before: true,
                through: 1,
                uncertain: 0
            })
        );
        assert!(is_taken(&second, number(writer, 1, 1)));
        let again = take(&second, number(writer, 2, 1));
        // Leaving in good order: what is dropped now wasn't written.
        second.freeze();
        drop(again);
        assert_eq!(
            refusal(&second, number(writer, 2, 1)),
            Some(TerminalSendError::Closed)
        );
        assert_eq!(second.begin(writer, 2), Err(TerminalSendError::Closed));

        let third = terminal.open();
        drop(take(&third, number(writer, 2, 2)));
        assert_eq!(third.known(writer).through, 2);
        assert!(is_taken(&terminal.open(), number(writer, 2, 2)));
    }

    #[test]
    fn inputs_settle_in_any_order() {
        let terminal = Terminal::new();
        let writer = Uuid::new_v4();
        let ledger = terminal.open();
        ledger.begin(writer, 1).unwrap();
        let mut inputs = (1..=5)
            .map(|index| Some(take(&ledger, number(writer, index, 1))))
            .collect::<Vec<_>>();
        inputs[2] = None;
        inputs[4] = None;
        assert_eq!(ledger.known(writer).through, 0);
        assert!(is_taken(&terminal.open(), number(writer, 3, 1)));
        inputs[0] = None;
        assert_eq!(ledger.known(writer).through, 1);
        inputs[1] = None;
        assert_eq!(ledger.known(writer).through, 3);
        inputs[3] = None;
        assert_eq!(ledger.known(writer).through, 5);
        assert_eq!(ledger.state().writers[0].later, [0; WINDOW_WORDS]);
    }

    #[test]
    fn an_input_never_overtakes_one_that_was_turned_away() {
        let (ledger, writer) = met();
        let after = |index: u64, after: u64| InputNumber {
            after,
            ..number(writer, index, 1)
        };
        let first = take(&ledger, after(1, 0));
        first.refuse();
        drop(first);
        assert!(is_missing(&ledger, after(2, 1)));
        let first = take(&ledger, after(1, 0));
        // On its way is far enough, and so is given up.
        let second = take(&ledger, after(2, 1));
        assert!(is_missing(&ledger, after(4, 3)));
        let fourth = take(&ledger, after(4, 2));
        assert_eq!(refusal(&ledger, after(5, 5)), Some(TerminalSendError::Full));
        drop((first, second, fourth));
        assert_eq!(ledger.known(writer).through, 2);
    }

    #[test]
    fn an_interrupt_drops_what_was_turned_away_before_it() {
        let terminal = Terminal::new();
        let writer = Uuid::new_v4();
        let first = terminal.open();
        first.begin(writer, 1).unwrap();
        let paste = take(&first, number(writer, 1, 1));
        paste.wrote(3, 9);
        std::mem::forget(paste);

        let ledger = terminal.open();
        ledger.begin(writer, 1).unwrap();
        let waiting = take(&ledger, number(writer, 3, 1));
        let refused = take(&ledger, number(writer, 5, 1));
        refused.refuse();
        drop(refused);
        let interrupt = take(&ledger, number(writer, 6, 1));
        interrupt.overtake();
        // The paste still has to be closed, and the third is on its way.
        assert_eq!(ledger.known(writer).through, 0);
        assert!(is_taken(&ledger, number(writer, 2, 1)));
        assert!(is_taken(&ledger, number(writer, 4, 1)));
        assert_eq!(
            take(&ledger, number(writer, 1, 1)).owed(0, 9),
            Owed::From(3)
        );
        assert_eq!(ledger.known(writer).through, 2);
        drop((waiting, interrupt));
        assert_eq!(ledger.known(writer).through, 6);
    }

    #[test]
    fn what_an_interrupt_dropped_is_dropped_for_the_next_daemon_too() {
        let terminal = Terminal::new();
        let writer = Uuid::new_v4();
        let first = terminal.open();
        first.begin(writer, 1).unwrap();
        let refused = take(&first, number(writer, 1, 1));
        refused.refuse();
        drop(refused);
        // The program has the interrupt before the one who sent it goes on.
        let interrupt = take(&first, number(writer, 2, 1));
        interrupt.writing(0, 1);
        interrupt.wrote(1, 1);
        interrupt.overtake();
        std::mem::forget(interrupt);

        let second = terminal.open();
        assert_eq!(second.begin(writer, 1).unwrap().through, 1);
        assert!(is_taken(&second, number(writer, 1, 1)));
    }

    #[test]
    fn what_an_interrupt_drops_as_the_terminal_goes_is_only_said() {
        let terminal = Terminal::new();
        let writer = Uuid::new_v4();
        let first = terminal.open();
        first.begin(writer, 1).unwrap();
        let refused = take(&first, number(writer, 1, 1));
        refused.refuse();
        drop(refused);
        let interrupt = take(&first, number(writer, 2, 1));
        first.freeze();
        interrupt.overtake();
        assert_eq!(first.known(writer).through, 1);
        drop(interrupt);

        let second = terminal.open();
        assert_eq!(second.begin(writer, 1).unwrap().through, 0);
        // It heard, and keeps no more than the interrupt.
        drop(take(&second, number(writer, 2, 2)));
        assert_eq!(second.known(writer).through, 2);
    }

    #[test]
    fn a_claim_waits_until_the_one_before_is_on_its_way() {
        let (ledger, writer) = met();
        let Ok(Claimed::New(first)) = ledger.claim(number(writer, 1, 1)) else {
            panic!("the first number is new");
        };
        assert!(ledger.order.try_lock().is_err());
        let typed = first.typed.clone();
        drop(first);
        assert!(is_taken(&ledger, number(writer, 1, 1)));
        drop(typed);
    }

    #[test]
    fn numbers_a_writer_gave_up_dont_hold_the_window() {
        let (ledger, writer) = met();
        let refused = take(&ledger, number(writer, 1, 1));
        refused.refuse();
        drop(refused);
        let last = take(&ledger, number(writer, WINDOW, 1));
        assert_eq!(
            refusal(&ledger, number(writer, WINDOW + 1, 1)),
            Some(TerminalSendError::Full)
        );
        // Refused, so it can still be sent.
        drop(take(&ledger, number(writer, 1, 1)));
        let next = take(&ledger, number(writer, WINDOW + 1, WINDOW));
        assert_eq!(ledger.known(writer).through, WINDOW - 1);
        drop(next);
        drop(last);
        assert_eq!(ledger.known(writer).through, WINDOW + 1);
        drop(take(&ledger, number(writer, 9 * WINDOW, 9 * WINDOW)));
        assert_eq!(ledger.known(writer).through, 9 * WINDOW);
        assert_eq!(ledger.state().writers[0].later, [0; WINDOW_WORDS]);
    }

    #[test]
    fn a_part_written_input_goes_on_where_it_stopped() {
        let terminal = Terminal::new();
        let writer = Uuid::new_v4();
        let first = terminal.open();
        first.begin(writer, 1).unwrap();
        let paste = take(&first, number(writer, 1, 1));
        assert_eq!(paste.encoded(100), 0);
        assert_eq!(paste.owed(0, 100), Owed::From(0));
        paste.writing(0, 100);
        paste.wrote(40, 100);
        // An interrupt overtakes what is left.
        let interrupt = take(&first, number(writer, 2, 1));
        interrupt.writing(0, 1);
        drop(interrupt);
        first.freeze();
        drop(paste);

        let second = terminal.open();
        assert!(is_taken(&second, number(writer, 2, 1)));
        let paste = take(&second, number(writer, 1, 1));
        assert_eq!(paste.owed(0, 100), Owed::From(40));
        // The same input in two frames.
        assert_eq!(paste.owed(0, 30), Owed::From(30));
        assert_eq!(paste.owed(30, 100), Owed::From(10));
        assert_eq!(paste.owed(50, 100), Owed::From(0));
        assert_eq!(second.known(writer).uncertain, 0);
        // Encoded otherwise than it was.
        assert_eq!(paste.owed(0, 112), Owed::End(60));
        assert_eq!(second.known(writer).uncertain, 1);
        paste.wrote(100, 100);
        drop(paste);
        assert_eq!(second.known(writer).through, 2);
        assert_eq!(second.state().writers[0].fronts, [None; FRONTS]);
    }

    #[test]
    fn a_write_the_daemon_died_in_is_never_repeated_and_is_said() {
        let terminal = Terminal::new();
        let writer = Uuid::new_v4();
        let first = terminal.open();
        first.begin(writer, 7).unwrap();
        let key = take(&first, number(writer, 7, 7));
        assert!(!key.is_torn());
        key.writing(0, 1);
        std::mem::forget(key);
        let next = take(&first, number(writer, 8, 7));
        std::mem::forget(next);

        // However often that repeats before the writer is back.
        for _ in 0..2 {
            let known = terminal.open().begin(writer, 7).unwrap();
            assert_eq!((known.through, known.uncertain), (6, 7));
        }
        let second = terminal.open();
        let key = take(&second, number(writer, 7, 7));
        assert!(key.is_torn());
        assert_eq!(key.owed(0, 1), Owed::End(1));
        drop(key);
        assert_eq!(second.known(writer).through, 7);
        assert_eq!(
            take(&second, number(writer, 8, 7)).owed(0, 1),
            Owed::From(0)
        );
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Ending {
        Leaves,
        Dies,
        DiesInWriteBeforeItsBytes,
        DiesInWriteAfterItsBytes,
    }

    const PASTE: usize = 1;
    const TYPED: [&[u8]; 4] = [b"ab", b"\x1b[200~wxyz\x1b[201~", b"c", b"\r"];

    /// Runs a daemon that takes everything its predecessors left of [`TYPED`]
    /// and writes three bytes at a time, unless it ends at step `at`. Returns
    /// the input in whose write it ended, or whether it ended elsewhere.
    fn serve(
        terminal: &Terminal,
        writer: Uuid,
        program: &mut Vec<u8>,
        ending: Option<(Ending, usize)>,
    ) -> (bool, Option<usize>) {
        use crate::terminal::worker::{
            admission::{Budget, Permit},
            input_queue::PendingInput,
        };

        let ledger = terminal.open();
        let mut queue = PendingInput::default();
        let mut step = 0;
        let mut ends = |endings: &[Ending]| {
            let now = ending.is_some_and(|(ending, at)| endings.contains(&ending) && at == step);
            step += usize::from(ending.is_some_and(|(ending, _)| endings.contains(&ending)));
            now
        };
        let end = |queue: PendingInput| {
            if ending.is_some_and(|(ending, _)| ending == Ending::Leaves) {
                ledger.freeze();
                drop(queue);
            } else {
                std::mem::forget(queue);
            }
        };
        let known = ledger.begin(writer, 1).unwrap();
        for (index, bytes) in TYPED.iter().enumerate() {
            if ends(&[Ending::Leaves, Ending::Dies]) {
                end(queue);
                return (true, None);
            }
            let input = number(writer, index as u64 + 1, known.through + 1);
            if input.number <= known.through {
                continue;
            }
            let Ok(Claimed::New(claim)) = ledger.claim(input) else {
                continue;
            };
            let mut permit = Budget::new(1).try_acquire().unwrap();
            Permit::attach_typed(&mut permit, claim.typed.unwrap());
            assert!(if index == PASTE {
                queue.admit_paste(bytes, true, Some(permit))
            } else {
                queue.admit_bytes(bytes, true, Some(permit))
            });
        }
        while !queue.is_empty() {
            if ends(&[Ending::Leaves, Ending::Dies]) {
                end(queue);
                return (true, None);
            }
            let bytes = queue.front()[..queue.front().len().min(3)].to_vec();
            let through = ledger.known(writer).through as usize;
            queue.writing();
            if ends(&[Ending::DiesInWriteBeforeItsBytes]) {
                end(queue);
                return (true, Some(through));
            }
            program.extend(&bytes);
            if ends(&[Ending::DiesInWriteAfterItsBytes]) {
                end(queue);
                return (true, Some(through));
            }
            queue.consume(bytes.len());
        }
        assert_eq!(ledger.known(writer).through, TYPED.len() as u64);
        (false, None)
    }

    #[test]
    fn everything_typed_arrives_once_wherever_the_daemon_ends() {
        for ending in [
            Ending::Leaves,
            Ending::Dies,
            Ending::DiesInWriteBeforeItsBytes,
            Ending::DiesInWriteAfterItsBytes,
        ] {
            for at in 0.. {
                let terminal = Terminal::new();
                let writer = Uuid::new_v4();
                let mut program = Vec::new();
                let (ended, in_write) = serve(&terminal, writer, &mut program, Some((ending, at)));
                if !ended {
                    assert!(at > TYPED.len(), "{ending:?} ended only {at} times");
                    break;
                }
                let before = program.len();
                // The next one fares no better, wherever it got to.
                serve(&terminal, writer, &mut program, Some((Ending::Leaves, at)));
                serve(&terminal, writer, &mut program, None);

                let uncertain = terminal.open().known(writer).uncertain;
                let mut expected = TYPED.map(<[u8]>::to_vec);
                if let Some(index) = in_write {
                    assert_eq!(uncertain, index as u64 + 1);
                    let earlier = TYPED[..index].concat().len();
                    expected[index].truncate(before - earlier);
                    if index == PASTE {
                        expected[index].extend(b"\x1b[201~");
                    }
                } else {
                    assert_eq!(uncertain, 0);
                }
                assert_eq!(
                    String::from_utf8_lossy(&program),
                    String::from_utf8_lossy(&expected.concat()),
                    "{ending:?} at {at}"
                );
            }
        }
    }

    #[test]
    fn a_ledger_is_read_only_for_its_own_execution_and_only_whole() {
        let mut terminal = Terminal::new();
        let writer = Uuid::new_v4();
        let ledger = terminal.open();
        let neighbour = Uuid::new_v4();
        for writer in [writer, neighbour] {
            ledger.begin(writer, 1).unwrap();
            drop(take(&ledger, number(writer, 1, 1)));
        }
        assert!(terminal.open().begin(writer, 1).unwrap().before);

        let file = options().open(terminal.path()).unwrap();
        file.write_all_at(&[0xff], SLOT as u64 + 20).unwrap();
        let damaged = terminal.open();
        assert!(!damaged.begin(writer, 1).unwrap().before);
        // Its neighbour kept its place.
        assert_eq!(damaged.state().writers[1].through, 1);
        assert_eq!(damaged.state().writers.len(), 3);
        let elsewhere = InputNumber {
            execution: Some(Uuid::new_v4()),
            ..number(writer, 2, 1)
        };
        assert_eq!(
            refusal(&damaged, elsewhere),
            Some(TerminalSendError::Closed)
        );

        terminal.holder = Uuid::new_v4();
        assert!(terminal.open().state().writers.is_empty());
        assert!(!terminal.open().begin(writer, 1).unwrap().before);
        terminal.execution = Uuid::new_v4();
        assert!(terminal.open().state().writers.is_empty());
        std::fs::remove_file(terminal.path()).unwrap();
        std::os::unix::fs::symlink("/dev/null", terminal.path()).unwrap();
        assert!(!terminal.open().begin(writer, 1).unwrap().before);
        assert!(terminal.path().symlink_metadata().unwrap().is_file());
    }

    /// The first daemon to meet a writer after its record was lost can end
    /// before the writer hears that it was.
    #[test]
    fn a_writer_is_only_known_by_what_it_typed() {
        let terminal = Terminal::new();
        let writer = Uuid::new_v4();
        for _ in 0..2 {
            assert!(!terminal.open().begin(writer, 7).unwrap().before);
        }
        let ledger = terminal.open();
        std::mem::forget(take(&ledger, number(writer, 7, 7)));
        assert!(terminal.open().begin(writer, 7).unwrap().before);
    }

    #[test]
    fn the_writer_that_wrote_longest_ago_makes_room() {
        let terminal = Terminal::new();
        let ledger = terminal.open();
        let writers = (0..WRITERS).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
        let mut waiting = writers
            .iter()
            .map(|writer| {
                ledger.begin(*writer, 1).unwrap();
                take(&ledger, number(*writer, 1, 1))
            })
            .collect::<Vec<_>>();
        let late = Uuid::new_v4();
        assert!(is_missing(&ledger, number(late, 1, 1)));
        assert_eq!(ledger.begin(late, 1), Err(TerminalSendError::Full));
        drop(waiting.remove(5));
        drop(waiting.remove(3));
        ledger.begin(late, 1).unwrap();
        drop(take(&ledger, number(late, 1, 1)));
        assert_eq!(ledger.known(writers[3]), Known::default());
        assert!(ledger.known(writers[5]).before);
        assert!(terminal.open().known(late).before);

        // The one that made room types on, and has to be met again first.
        let next = InputNumber {
            after: 1,
            ..number(writers[3], 2, 1)
        };
        assert!(is_missing(&ledger, next));
        assert!(!ledger.begin(writers[3], 1).unwrap().before);
    }

    #[test]
    fn a_ledger_that_cant_be_written_is_forgotten() {
        let terminal = Terminal::new();
        let writer = Uuid::new_v4();
        let ledger = terminal.open();
        ledger.begin(writer, 1).unwrap();
        ledger.state().storage.as_mut().unwrap().file = File::open("/dev/null").unwrap();
        drop(take(&ledger, number(writer, 1, 1)));
        assert!(is_taken(&ledger, number(writer, 1, 1)));
        assert!(!terminal.path().exists());
        assert!(!terminal.open().begin(writer, 1).unwrap().before);
    }
}
