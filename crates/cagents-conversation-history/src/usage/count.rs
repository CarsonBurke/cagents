//! Keeps the counts up to date, a small step at a time.
use super::find::{self, Root, Transcript};
use super::read::{self, Place};
use super::store::{Progress, Store, Turn};
use crate::agent::Provider;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// How much of a transcript a step reads.
const BUDGET: u64 = 4 << 20;
/// How long after it was made a response is counted. A conversation cagents
/// started moments ago may not be known yet to be one whose cost is reported.
pub const SETTLING_MS: i64 = 60_000;
/// How often what was read is saved while more waits. A save writes a page of
/// the file once however much on it changed, so fewer of them write less; a
/// restart reads again what was read since the last.
const SAVE_MS: i64 = 60_000;
/// How many new responses are held before they are saved, which take about
/// 4 MB of memory besides the rows they add to.
const HELD: usize = 200_000;

/// What a look over the transcripts goes by.
#[derive(Debug, Default)]
pub struct Sweep<'a> {
    pub roots: &'a [Root],
    /// The running conversations whose cost is reported as their turns end,
    /// by session, each with from when it is known to run. What they use is
    /// counted a turn at a time, together with its cost.
    pub running: HashMap<String, i64>,
    pub now_ms: i64,
}

/// The file name and conversation that the copies of a transcript share. Some
/// helpers' files have the same name in every conversation.
fn kept_as(transcript: &Transcript) -> (Option<OsString>, Option<String>) {
    (
        transcript.path.file_name().map(OsStr::to_owned),
        match transcript.provider {
            Provider::Muse => find::muse_conversation(&transcript.path).map(str::to_owned),
            _ => find::claude_conversation(&transcript.path).map(str::to_owned),
        },
    )
}

/// Reads what is new in every transcript into a [`Store`].
pub struct Counter {
    store: Store,
    places: HashMap<PathBuf, Place>,
    /// Until when each conversation with a reported cost has settled.
    settled: HashMap<String, i64>,
    running: HashMap<String, i64>,
    /// How long each transcript was when nothing more could be read from it:
    /// its last record may be cut off, or it can't be opened.
    done: HashMap<PathBuf, u64>,
    /// Transcripts whose next record at `offset` was held because its
    /// timestamp exceeded `until_ms`. Re-reading them before `until_ms`
    /// reaches `held_at_ms` would hit the exact same record and make zero
    /// progress.
    held: HashMap<PathBuf, (u64, i64)>,
    pending: VecDeque<Transcript>,
    /// Those of `pending` that a turn which ended waits for. Its cost is saved
    /// already, so what it used is saved as soon as they are read.
    ended: HashSet<PathBuf>,
    progress: Progress,
    /// When the transcripts were looked over the time before.
    before_ms: Option<i64>,
    /// Latest timestamp passed to `sweep`, used to judge held transcripts on
    /// `settle`.
    last_now_ms: i64,
    saved_ms: i64,
    /// Whether anything was read or found unreadable since the last save.
    unsaved: bool,
}

impl Counter {
    pub fn open(path: &Path) -> Result<Self, String> {
        let store = Store::open(path)?;
        Ok(Self {
            places: store.places()?,
            settled: store.settled()?,
            progress: store.progress()?,
            store,
            running: HashMap::new(),
            done: HashMap::new(),
            held: HashMap::new(),
            pending: VecDeque::new(),
            ended: HashSet::new(),
            before_ms: None,
            last_now_ms: 0,
            saved_ms: 0,
            unsaved: false,
        })
    }

    pub fn store(&mut self) -> &mut Store {
        &mut self.store
    }

    /// Whether any transcript waits to be read.
    pub fn idle(&self) -> bool {
        self.pending.is_empty()
    }

    /// Looks for what is new since the last time, by size alone.
    pub fn sweep(&mut self, sweep: Sweep<'_>, cancel: &AtomicBool) -> Result<(), String> {
        let found = find::transcripts(sweep.roots, cancel);
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let paths: HashSet<&Path> = found.iter().map(|found| found.path.as_path()).collect();
        // A transcript is only gone where its root could be looked through: an
        // unmounted disk must not have everything on it read again.
        let gone: Vec<PathBuf> = self
            .places
            .keys()
            .filter(|path| !paths.contains(path.as_path()))
            .filter(|path| {
                sweep
                    .roots
                    .iter()
                    .any(|root| path.starts_with(&root.path) && root.path.exists())
            })
            .cloned()
            .collect();
        drop(paths);
        if !gone.is_empty() {
            self.store.forget(gone.iter().map(PathBuf::as_path))?;
            for path in &gone {
                self.places.remove(path);
                self.done.remove(path);
                self.held.remove(path);
            }
        }
        self.running = sweep.running;
        self.last_now_ms = sweep.now_ms;
        let ended = std::mem::take(&mut self.ended);
        let (ended, rest): (Vec<_>, Vec<_>) = found
            .into_iter()
            .filter(|transcript| self.wants(transcript, sweep.now_ms))
            .partition(|transcript| ended.contains(&transcript.path));
        self.pending = find::order(rest);
        self.put_first(ended);
        self.before_ms = self.progress.at_ms;
        self.progress.at_ms = Some(sweep.now_ms);
        self.unsaved = true;
        self.save(sweep.now_ms)
    }

    /// Adds what started running since the last look, as in
    /// [`Sweep::running`]: a chat can be resumed while its transcript still
    /// waits to be read.
    pub fn resumed(&mut self, running: impl IntoIterator<Item = (String, i64)>) {
        self.running.extend(running);
    }

    /// Takes the totals a conversation reported at the end of a turn, and
    /// puts its transcripts first, those under any of the `roots`.
    pub fn settle(
        &mut self,
        turn: &Turn<'_>,
        transcript: Option<&Path>,
        roots: &[Root],
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        self.store.settle(turn)?;
        if turn.now.cost.is_some() {
            self.settled.insert(turn.session.to_owned(), turn.now.at_ms);
        }
        if let Some(path) = transcript {
            let now_ms = self.last_now_ms.max(turn.now.at_ms);
            let mut found = find::of_conversation(roots, turn.provider, path, cancel);
            let paths: HashSet<PathBuf> = found.iter().map(|found| found.path.clone()).collect();
            found.retain(|transcript| self.wants(transcript, now_ms));
            // Copies of it kept elsewhere may have to count before it, too.
            let kept: HashSet<_> = found.iter().map(kept_as).collect();
            let (copies, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
                .into_iter()
                .filter(|transcript| !paths.contains(&transcript.path))
                .partition(|transcript| kept.contains(&kept_as(transcript)));
            self.pending = rest.into();
            self.ended.retain(|path| !paths.contains(path));
            found.extend(copies);
            self.put_first(found);
        }
        Ok(())
    }

    /// Has the transcripts of a turn that ended read before all others.
    fn put_first(&mut self, transcripts: Vec<Transcript>) {
        for transcript in find::order(transcripts).into_iter().rev() {
            self.ended.insert(transcript.path.clone());
            self.pending.push_front(transcript);
        }
    }

    fn wants(&self, transcript: &Transcript, now_ms: i64) -> bool {
        let place = self.places.get(&transcript.path);
        if place.is_some_and(|place| place.offset == transcript.len)
            || self.done.get(&transcript.path) == Some(&transcript.len)
        {
            return false;
        }
        let offset = place.map_or(0, |place| place.offset);
        if let Some(&(held_offset, held_at_ms)) = self.held.get(&transcript.path)
            && offset == held_offset
            && transcript.len >= held_offset
            && self
                .until(transcript, now_ms)
                .is_some_and(|until| held_at_ms > until)
        {
            return false;
        }
        true
    }

    /// Until when the responses in `transcript` are to be counted.
    fn until(&self, transcript: &Transcript, now_ms: i64) -> Option<i64> {
        (transcript.provider == Provider::Claude).then(|| {
            find::claude_conversation(&transcript.path)
                .and_then(|session| {
                    let seen = self.running.get(session)?;
                    // Its last turn may have been cut short before this one
                    // began, and never settles.
                    Some(
                        self.settled
                            .get(session)
                            .copied()
                            .unwrap_or(seen - SETTLING_MS),
                    )
                })
                .unwrap_or(now_ms - SETTLING_MS)
        })
    }

    /// Reads one step, and answers how many bytes it took: `None` once
    /// nothing waits.
    pub fn step(&mut self, now_ms: i64, cancel: &AtomicBool) -> Result<Option<u64>, String> {
        // Where the last save failed and one is still due, it comes before
        // more is read.
        self.save_if_due(now_ms)?;
        let Some(transcript) = self.pending.front().cloned() else {
            return Ok(None);
        };
        let place = self.places.get(&transcript.path);
        let Some(step) = read::step(
            transcript.provider,
            &transcript.path,
            place.unwrap_or(&Place::default()),
            BUDGET,
            self.until(&transcript, now_ms),
            cancel,
        ) else {
            // It is gone, or can't be read as it is.
            if !cancel.load(std::sync::atomic::Ordering::Relaxed) {
                self.held.remove(&transcript.path);
                self.done.insert(transcript.path, transcript.len);
                self.passed(now_ms)?;
            }
            return Ok(Some(0));
        };
        if place != Some(&step.place) {
            self.store.advance(
                transcript.provider,
                &transcript.account,
                &transcript.path,
                &step.used,
                &step.place,
            )?;
            self.places
                .insert(transcript.path.clone(), step.place.clone());
        }
        if let Some(held_at_ms) = step.held_at_ms {
            self.held
                .insert(transcript.path.clone(), (step.place.offset, held_at_ms));
        } else {
            self.held.remove(&transcript.path);
        }
        if !step.more {
            if step.held_at_ms.is_none() {
                self.done.insert(transcript.path, transcript.len);
            }
            self.passed(now_ms)?;
        } else {
            self.unsaved = true;
            self.save_if_due(now_ms)?;
        }
        Ok(Some(step.bytes))
    }

    /// Goes on to the next transcript.
    fn passed(&mut self, now_ms: i64) -> Result<(), String> {
        self.unsaved = true;
        let ended = self
            .pending
            .pop_front()
            .is_some_and(|transcript| self.ended.remove(&transcript.path));
        if ended && self.ended.is_empty() {
            return self.save(now_ms);
        }
        self.save_if_due(now_ms)
    }

    /// Saves what was read, once nothing more waits or enough is held.
    fn save_if_due(&mut self, now_ms: i64) -> Result<(), String> {
        // The clock can be set back.
        let recent = (0..SAVE_MS).contains(&(now_ms - self.saved_ms));
        if self.unsaved && (self.pending.is_empty() || !recent || self.store.waiting() >= HELD) {
            self.save(now_ms)?;
        }
        Ok(())
    }

    fn save(&mut self, now_ms: i64) -> Result<(), String> {
        let behind = self
            .pending
            .iter()
            .filter(|transcript| {
                self.places
                    .get(&transcript.path)
                    .is_none_or(|place| !place.whole)
                    // One that appeared since the last look only holds what
                    // was used since.
                    && self
                        .before_ms
                        .is_none_or(|before| transcript.modified_ms < before)
            })
            .map(|transcript| transcript.modified_ms);
        let mut progress = Progress {
            at_ms: self.progress.at_ms,
            ..Progress::default()
        };
        for modified_ms in behind {
            progress.since_ms = progress.since_ms.max(Some(modified_ms));
            progress.left += 1;
        }
        self.store.save(progress)?;
        self.saved_ms = now_ms;
        self.progress = progress;
        self.unsaved = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
