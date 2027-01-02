//! The permission mode each conversation is to have, where a process it is
//! opened in may allow more.
//!
//! A conversation opened again, under another account or after its process
//! ended, starts in the mode it was launched with. The person can have chosen
//! a narrower one since, which counts from the moment they choose it, also
//! where the provider never confirmed it. So it is kept here from before the
//! provider is told, and until a process has it nothing begins a turn there. A
//! wider choice counts only once a process shows it. All of it is saved, so a
//! daemon that ends in between leaves one that holds to it as well.
//!
//! Once a process has the mode, it stays kept for the next one, and follows
//! what this one changes to, for as long as the launch would allow more.
//!
//! A process can also [go](Held::went_to) to a mode that nobody chose here, as
//! where the person types `/plan` or approves a plan, or its agent plans by
//! itself. That is kept too, and so is what the process goes to from there, but
//! only where the launch is known to allow more. Once it has what it was launched
//! in again, nothing is kept.
//!
//! A daemon can end before it hears of the last change. So where the process that
//! the next one finds has a mode that allows less than the one saved, it has gone
//! on to that since, and isn't given the older one.
//!
//! Codex can also open a conversation in a wider mode that nobody chose. So
//! that such a one is told from the person's, also by the next daemon, the
//! last mode they chose that a Codex process had is saved beside these, or else
//! the one the conversation started in, whoever started it. It is owed to
//! nobody. Only where the conversation has moved to another account since, whose
//! configuration can name another mode, a process that opens it is given the
//! one it started in.
//!
//! A caller can hold the registry while it asks what is owed, so what a
//! process shows is only noted here, and saved with the next
//! [`OwedModes::save`].
//!
//! Whoever tells a process its permission mode, or says which one its
//! conversation is to have, [holds](OwedModes::hold) the conversation's mode
//! from before they read or change what is saved of it until they have. So a
//! mode the person chose is never undone by an older one.
//!
//! A process that doesn't take the mode is told it again while it rests, less
//! and less often. It is never left with the wider one it has instead.
//!
//! A person can also change the mode of a conversation outside cagents, as in
//! the provider's own terminal, and a process can end before the daemon hears of
//! a change. So beside a mode it is saved until [when](OwedModes::knows) cagents
//! knew of every change. Where the conversation's own record names a later one
//! that allows less, that one counts, and the chat [offers](Held::offer)
//! the one kept before.
//!
//! A fork is [owed](OwedModes::forked) the mode of the chat it was made from.
//!
//! Two kinds hold nothing up for good where the process refuses them, or doesn't
//! answer in time. One that nobody is known to have chosen, which the
//! provider's own record of the conversation named, is dropped, and the
//! conversation goes on as launched. One that allows more than the mode the
//! process has is let go there: the conversation goes on with less, and its
//! next process, which can have another account, is given it again.

use super::SharedHost;
use crate::{chat::ForkMade, host::model::Registry};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use uuid::Uuid;

mod noted;
use noted::Noted;

/// Modes by the ID each conversation has with its provider, which every
/// process of it shares.
type Modes = BTreeMap<String, String>;

/// What the ID of a conversation follows where its mode is saved as one its
/// provider's record named. No provider's ID begins like this.
pub(super) const RECORDED: &str = "recorded:";

/// What it follows where the mode is the most the conversation is to have. No
/// provider's ID begins like this either.
const MOST: &str = "most:";

/// What it follows where not a mode is saved, but what the conversation's next
/// process has to finish.
const TO_DO: &str = "to-do:";

/// What it follows where it is saved until when, in Unix milliseconds, cagents
/// knew what became of the conversation's mode.
const KNOWN: &str = "known:";

/// All that the ID of a conversation can follow in what is saved.
const SAVED_AS: [&str; 8] = [
    "",
    RECORDED,
    MOST,
    TO_DO,
    KNOWN,
    Origin::Chosen.prefix(),
    Origin::Started.prefix(),
    Origin::Moved.prefix(),
];

/// How long a process that was told a mode has to show it before it is told
/// again for something that is to be sent there.
const TOLD_AGAIN: Duration = Duration::from_secs(1);
/// The longest a process at rest goes without being told again.
const TOLD_RARELY: Duration = Duration::from_secs(10 * 60);
/// How long after a process was told a mode what it changes to can still
/// follow from an earlier choice.
const TOLD_LATELY: Duration = Duration::from_secs(5);
/// How long a wider mode the person chose can be on its way to a process at
/// rest, which can start again to take it up. After that it wasn't taken.
const WIDER_ARRIVES: Duration = Duration::from_secs(15);
/// After how many times it is said that a process doesn't take its mode.
const UNTAKEN: u32 = 2;
/// How long a process at rest that says nothing of its mode is waited for, where
/// it can go on without that. A little less than a message waits, so that goes.
pub(super) const UNANSWERED: Duration = Duration::from_secs(5);

/// A mode a process had that counts as chosen wherever its conversation goes.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Confirmed {
    mode: String,
    origin: Origin,
}

/// What a [`Confirmed`] mode is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The person chose it.
    Chosen,
    /// The conversation started in it, on the account it still has.
    Started,
    /// It started in it, on another account.
    Moved,
}

impl Origin {
    const ALL: [Self; 3] = [Self::Chosen, Self::Started, Self::Moved];

    /// What the ID of the conversation follows where the mode is saved. No
    /// provider's ID begins like this.
    const fn prefix(self) -> &'static str {
        match self {
            Self::Chosen => "confirmed:",
            Self::Started => "started:",
            Self::Moved => "moved:",
        }
    }
}

/// How a mode came to be kept. Not saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeptBy {
    /// The person chose it, or it is what the conversation is to have anyway.
    Choice,
    /// A process [went](Held::went_to) to it, and nobody chose one here since.
    /// The next daemon follows it as one that was chosen.
    Process,
    /// An earlier daemon saved it, and no process was opened here or had it
    /// since.
    EarlierDaemon,
}

/// The mode one conversation is to have.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Owed {
    mode: String,
    /// Whether only its provider's own record named it. So nothing waits for it
    /// once a process didn't take it, unlike for one the person chose or the
    /// conversation started in.
    recorded: bool,
    /// Whether that is only the most it is to have. So a process that opens
    /// with less has what it is to, and isn't told this one.
    most: bool,
    kept_by: KeptBy,
    /// What is known of it in the conversation's process. The next process
    /// has yet to be given it.
    process: Option<Process>,
}

#[derive(Debug, Clone, PartialEq)]
struct Process {
    instance: Uuid,
    /// Whether it had the mode, which then follows what it changes to.
    had: bool,
    /// Whether the conversation goes on there without the mode, which allows
    /// more than the one it has.
    let_go: bool,
    /// The turn during which the person chose the mode there. That one may go
    /// on while the provider takes the mode up.
    turn: Option<u64>,
    /// Whether the provider said that it doesn't take the mode now, so only
    /// what goes to that turn itself still may.
    refused: bool,
    /// A wider mode the person chose since, which counts once it shows.
    wider: Option<String>,
    /// When they chose that, while it can still be on its way. The one owed
    /// isn't given meanwhile.
    wider_since: Option<Instant>,
    /// Modes they chose there before the last one, which it can still report.
    /// That says nothing newer.
    earlier: Vec<String>,
    /// When it was last told a mode.
    told: Option<Instant>,
    /// When it was last told the one owed, and how often since something
    /// could have changed what it answers.
    tried: Option<Instant>,
    tries: u32,
    /// When it was first told that at rest. What a provider answers during a
    /// turn can say nothing of after that.
    asked: Option<Instant>,
    /// Whether what it refused by then can still show, which is no answer.
    stale: bool,
    /// Whether it was told that during a turn, and not at rest since.
    told_in_turn: bool,
    /// The turn it was last looked at in, and whether that was running.
    seen: Option<(u64, bool)>,
    /// The last mode it showed that nobody chose: the one it opened in, or a
    /// wider one it went to by itself. Another than that can be a choice.
    unchosen: Option<String>,
    /// The mode it had as the person chose the one owed, where no look noted
    /// one since. A narrower one than either is newer than that choice.
    chosen_in: Option<String>,
}

impl Owed {
    /// What is known of the process `instance`, which the conversation is in.
    fn running(&mut self, instance: Uuid) -> &mut Process {
        let process = self.process.get_or_insert_with(|| Process::new(instance));
        if process.instance != instance {
            *process = Process::new(instance);
        }
        process
    }

    /// When the process `instance` was told at rest the mode, which it has yet
    /// to have.
    fn unanswered(&self, instance: Uuid) -> Option<Instant> {
        let process = self.process.as_ref()?;
        let waits = process.instance == instance && !process.goes_on();
        process.asked.filter(|_| waits)
    }

    /// Whether an earlier daemon saved it, and nobody has told the process a mode
    /// here since. That can have gone on to another before it was heard of.
    fn is_from_before(&self) -> bool {
        let told = |process: &Process| process.told.is_some() || process.wider.is_some();
        self.kept_by == KeptBy::EarlierDaemon && !self.process.as_ref().is_some_and(told)
    }

    /// Whether the process, which rests as `shown` without the mode, had its
    /// time to take it. A wider one the person chose may still arrive.
    fn is_untaken(&self, shown: &Shown<'_>) -> bool {
        let process = self.process.as_ref();
        let stale = process.is_some_and(|process| process.stale);
        shown.turn.is_none()
            && process.is_some_and(|process| process.wider_since.is_none())
            && self.unanswered(shown.instance).is_some_and(|asked| {
                let refused = shown.refused.filter(|_| !stale);
                refused.is_some_and(|refused| (shown.same)(refused, &self.mode))
                    || asked.elapsed() >= UNANSWERED
            })
    }

    /// The modes the process `instance` can still report though the person
    /// chose another since.
    fn overtaken(before: Option<&Self>, instance: Uuid, late: Option<&str>) -> Vec<String> {
        let mut earlier: Vec<String> = late.map(str::to_owned).into_iter().collect();
        if let Some(owed) = before
            && let Some(process) = &owed.process
            && process.instance == instance
        {
            earlier.extend(process.earlier.iter().chain(&process.wider).cloned());
            if !process.had {
                earlier.push(owed.mode.clone());
            }
        }
        earlier.sort();
        earlier.dedup();
        earlier
    }
}

impl Process {
    fn new(instance: Uuid) -> Self {
        Self {
            instance,
            had: false,
            let_go: false,
            turn: None,
            refused: false,
            wider: None,
            wider_since: None,
            earlier: Vec::new(),
            told: None,
            tried: None,
            tries: 0,
            asked: None,
            stale: false,
            told_in_turn: false,
            seen: None,
            unchosen: None,
            chosen_in: None,
        }
    }

    /// Whether the conversation goes on there, with the mode or without.
    fn goes_on(&self) -> bool {
        self.had || self.let_go
    }

    /// The conversation goes on there without the mode, in the one `shown`.
    /// Another it changes to from then on is a choice, also before the next look.
    fn lets_go(&mut self, shown: &str) {
        self.let_go = true;
        self.unchosen.get_or_insert_with(|| shown.to_owned());
    }

    /// Forgets how often it was told, as something can have changed since.
    fn anew(&mut self) {
        self.tried = None;
        self.tries = 0;
        self.asked = None;
    }

    /// How long until it is told again by itself.
    fn told_again_in(&self) -> Duration {
        self.tried.map_or(Duration::ZERO, |tried| {
            again_after(self.tries).saturating_sub(tried.elapsed())
        })
    }

    /// Whether it can still report `mode`, which an earlier choice asked for.
    /// Once it `had` the last one, only for a moment, or while a later choice is
    /// on its way: from then on what it changes to is new.
    fn reports_late(&self, mode: &str, same: &dyn Fn(&str, &str) -> bool) -> bool {
        let lately = |at: Option<Instant>, time: Duration| at.is_some_and(|at| at.elapsed() < time);
        (!self.had || lately(self.told, TOLD_LATELY) || lately(self.wider_since, WIDER_ARRIVES))
            && self.earlier.iter().any(|earlier| same(earlier, mode))
    }

    /// Whether `mode`, which it shows, is an earlier choice it wasn't through
    /// with when it had the `owed` one.
    fn is_overtaken(
        &self,
        owed: &str,
        mode: &str,
        same: &dyn Fn(&str, &str) -> bool,
        within: &dyn Fn(&str, &str) -> bool,
    ) -> bool {
        self.had && !within(mode, owed) && self.reports_late(mode, same)
    }
}

/// How long a process that was told its mode `tries` times is left alone.
fn again_after(tries: u32) -> Duration {
    Duration::from_secs(1 << tries.min(10)).min(TOLD_RARELY)
}

/// How much was noted when a look at a process began, before it read anything
/// there.
#[derive(Debug, Clone, Copy)]
pub(super) struct Before {
    releases: u64,
    changes: u64,
}

/// A conversation's process, as it was read.
pub(super) struct Shown<'a> {
    /// The chat's own ID, by which its mode is held until its provider names
    /// the conversation.
    pub chat: &'a str,
    pub before: Before,
    pub instance: Uuid,
    /// The mode it has. `None` while it can't be told.
    pub mode: Option<&'a str>,
    /// The mode that counts from its next turn, where that is another. The one
    /// it has is then only what a turn under way still has, and nobody's
    /// choice.
    pub next: Option<&'a str>,
    /// The mode it was told last where it answered that it doesn't take it,
    /// if its answer is [waited for](OwedModes::is_unanswered).
    pub refused: Option<&'a str>,
    /// The turn it runs.
    pub turn: Option<u64>,
    /// Whether what is about to be sent goes to that turn itself.
    pub joins_turn: bool,
    /// Whether two names mean one mode.
    pub same: &'a dyn Fn(&str, &str) -> bool,
    /// Whether the first mode is known to allow no more than the second.
    pub within: &'a dyn Fn(&str, &str) -> bool,
    /// Whether the next process could allow more than a mode.
    pub outlasts: &'a dyn Fn(&str) -> bool,
    /// Whether the next process is known to start in one that allows more.
    pub starts_in_more: &'a dyn Fn(&str) -> bool,
    /// Whether the conversation goes on in the mode it has where the process
    /// doesn't take this one.
    pub goes_on_without: &'a dyn Fn(&str) -> bool,
    /// Whether what the process may do is known to be no more than a mode, also
    /// where no mode stands for that.
    pub stays_within: &'a dyn Fn(&str) -> bool,
}

/// What a look at a conversation's process is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Look {
    Nothing,
    /// Its mode can have changed.
    Follow,
    /// It is to be told the mode it is to have.
    Give,
}

#[derive(Default)]
pub(in crate::host) struct OwedModes {
    state: Mutex<State>,
    released: Condvar,
}

#[derive(Default)]
struct State {
    owed: Noted<Owed>,
    saved: Modes,
    /// Whether `saved` was read since it was last compared with all the rest.
    loaded: bool,
    /// The mode the person last chose for each conversation, wider ones too.
    chosen: Modes,
    /// The one of those that a process had since, where it still counts, or
    /// the one it started in.
    confirmed: Noted<Confirmed>,
    /// The conversations whose mode someone holds.
    held: BTreeSet<String>,
    /// How often someone let go of a mode so far.
    releases: u64,
    /// Which of those was the last of each conversation.
    released: BTreeMap<String, u64>,
    /// How often a look changed what is noted so far.
    changes: u64,
    /// Which of those was the last of each conversation.
    changed: BTreeMap<String, u64>,
    /// The process each held one leaves for another, which is to be given the
    /// mode.
    leaves: BTreeMap<String, Uuid>,
    /// The mode each conversation that is being opened under another account
    /// loses with the one it had.
    left: Modes,
    /// What the next process of each conversation has to finish.
    to_do: Noted<ToDo>,
    /// Until when each conversation's mode changed only as cagents knew.
    known: Noted<u64>,
    /// What each conversation had instead of the mode kept for it, since that
    /// was changed outside cagents.
    offered: BTreeMap<String, Offer>,
    /// The forks this daemon was told of, as it was last told.
    forks: BTreeMap<String, ForkMade>,
}

/// A mode that no longer counts, which the person can choose again.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Offer {
    /// The mode the conversation has instead. `None` where no mode stands for
    /// what it may do.
    pub instead: Option<String>,
    pub mode: String,
}

/// What a process [left to do](crate::chat::Snapshot::left_to_do).
struct ToDo {
    /// The process that said so, if this daemon had it.
    by: Option<Uuid>,
    /// Empty where nothing is left.
    left: String,
}

/// One conversation's permission mode, held until this is dropped.
pub(super) struct Held {
    modes: Arc<OwedModes>,
    conversation: String,
}

impl Held {
    /// The conversation leaves the process `instance`. Nothing begins a turn
    /// in the next one until that [has](Self::has) the mode, also where it
    /// shows it already: what an agent changes it to there is newer only from
    /// then on.
    pub(super) fn leaves(&self, instance: Uuid) {
        let mut state = self.modes.state();
        state.leaves.insert(self.conversation.clone(), instance);
    }

    /// The record of the conversation names what allows less than the mode kept,
    /// which was chosen before that. So that counts as chosen, and the one kept
    /// is only [offered](OwedModes::offered), and what it
    /// [falls back](OwedModes::falls_back) to. Where no mode stands for what the
    /// record names, the one kept is the most the next process may have.
    pub(super) fn offer(&self, offer: Offer) {
        let mut state = self.modes.state();
        state.chosen.remove(&self.conversation);
        state.confirmed.remove(&self.conversation);
        let owed = Owed {
            mode: offer.instead.as_ref().unwrap_or(&offer.mode).clone(),
            recorded: false,
            most: offer.instead.is_none(),
            kept_by: KeptBy::Choice,
            process: None,
        };
        state.owed.insert(self.conversation.clone(), owed);
        state.offered.insert(self.conversation.clone(), offer);
    }

    /// Notes that the conversation is owed `mode`, or nothing.
    pub(super) fn owe(&self, mode: Option<&str>) {
        self.modes.note(&self.conversation, mode);
    }

    /// The person chose `mode`, which counts from now on, and the process
    /// `instance` is about to be told, during `turn` if it runs one. It can
    /// still report the one they chose before, if that comes `late`. It has
    /// `shown` so far, where that is known.
    pub(super) fn choose(
        &self,
        mode: &str,
        instance: Uuid,
        turn: Option<u64>,
        late: Option<&str>,
        shown: Option<&str>,
    ) {
        let mut state = self.modes.state();
        // Only a turn that was not kept from beginning may go on.
        let turn = match state.owed.get(&self.conversation) {
            Some(Owed {
                process: Some(process),
                ..
            }) if process.instance == instance => {
                turn.filter(|turn| process.goes_on() || process.turn == Some(*turn))
            }
            Some(_) => None,
            None => turn,
        };
        let before = state.owed.get(&self.conversation);
        let now = Some(Instant::now());
        let owed = Owed {
            mode: mode.to_owned(),
            recorded: false,
            most: false,
            kept_by: KeptBy::Choice,
            process: Some(Process {
                turn,
                earlier: Owed::overtaken(before, instance, late),
                chosen_in: shown.map(str::to_owned),
                told: now,
                tried: now,
                tries: 1,
                ..Process::new(instance)
            }),
        };
        state.owed.insert(self.conversation.clone(), owed);
    }

    /// The person chose `mode`, which allows more than the one owed. That
    /// stands until the process shows this one, and isn't given meanwhile.
    pub(super) fn choose_wider(&self, mode: &str, instance: Uuid) {
        if let Some(owed) = self.modes.state().owed.get_mut(&self.conversation) {
            let process = owed.running(instance);
            let overtaken = process.wider.replace(mode.to_owned());
            process.earlier.extend(overtaken);
            process.earlier.retain(|earlier| earlier != mode);
            process.wider_since = Some(Instant::now());
        }
    }

    /// The process `instance` has `mode`, which stays kept where it
    /// `outlasts` that process, or while one chosen before can still come
    /// `late` and take its place there.
    pub(super) fn has(&self, mode: &str, instance: Uuid, outlasts: bool, late: Option<&str>) {
        let mut state = self.modes.state();
        let before = state.owed.get(&self.conversation);
        let earlier = Owed::overtaken(before, instance, late);
        if outlasts || !earlier.is_empty() {
            let owed = Owed {
                mode: mode.to_owned(),
                recorded: state.is_recorded(&self.conversation, mode),
                most: false,
                kept_by: KeptBy::Choice,
                process: Some(Process {
                    had: true,
                    earlier,
                    told: Some(Instant::now()),
                    ..Process::new(instance)
                }),
            };
            state.owed.insert(self.conversation.clone(), owed);
        } else {
            state.owed.remove(&self.conversation);
        }
    }

    /// The process `instance` went to `mode`, which nobody chose here. The next
    /// one is known to start in one that allows more.
    pub(super) fn went_to(&self, mode: &str, instance: Uuid) {
        let owed = Owed {
            mode: mode.to_owned(),
            recorded: false,
            most: false,
            kept_by: KeptBy::Process,
            process: Some(Process {
                had: true,
                ..Process::new(instance)
            }),
        };
        self.modes.put_back(&self.conversation, Some(owed));
    }

    /// The provider said that it doesn't take the mode it was told.
    pub(super) fn refused(&self) {
        let mut state = self.modes.state();
        let owed = state.owed.get_mut(&self.conversation);
        if let Some(process) = owed.and_then(|owed| owed.process.as_mut()) {
            process.refused = true;
            process.anew();
        }
    }

    /// Notes what the person chose, whether or not it counts yet. Returns
    /// what they chose before.
    pub(super) fn note_choice(&self, mode: Option<String>) -> Option<String> {
        let mut state = self.modes.state();
        state.offered.remove(&self.conversation);
        state.knows(&self.conversation, super::now());
        match mode {
            Some(mode) => state.chosen.insert(self.conversation.clone(), mode),
            None => state.chosen.remove(&self.conversation),
        }
    }

    /// Notes that a process has `mode`, which the person chose.
    pub(super) fn confirms(&self, mode: String) {
        let mut state = self.modes.state();
        let before = state.confirmed.get(&self.conversation);
        if before.is_none_or(|before| before.mode != mode) {
            let origin = Origin::Chosen;
            let confirmed = Confirmed { mode, origin };
            state.confirmed.insert(self.conversation.clone(), confirmed);
        }
    }

    /// The person chose `mode`, which counts instead of another that a process
    /// had. Returns what was noted before, to [put back](Self::confirms_again).
    pub(super) fn overrules(&self, mode: &str) -> Option<Confirmed> {
        let mut state = self.modes.state();
        let before = state.confirmed.get(&self.conversation).cloned();
        if before.as_ref().is_some_and(|before| before.mode != mode) {
            state.confirmed.remove(&self.conversation);
        }
        before
    }

    pub(super) fn confirms_again(&self, before: Option<Confirmed>) {
        let mut state = self.modes.state();
        match before {
            Some(before) => state.confirmed.insert(self.conversation.clone(), before),
            None => state.confirmed.remove(&self.conversation),
        };
    }

    /// Undoes what was noted since `before` was [read](OwedModes::row).
    pub(super) fn put_back(&self, before: Option<Owed>) {
        self.modes.put_back(&self.conversation, before);
    }

    pub(super) fn save(&self, registry: &mut Registry) -> Result<(), String> {
        self.modes.save(registry)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut state = self.modes.state();
        state.held.remove(&self.conversation);
        state.releases += 1;
        let release = state.releases;
        state.released.insert(self.conversation.clone(), release);
        state.leaves.remove(&self.conversation);
        drop(state);
        self.modes.released.notify_all();
    }
}

impl State {
    /// Whether someone let go of the mode of `conversation`, or a look changed
    /// what is noted of it, since it was as `before`.
    fn is_newer(&self, conversation: &str, before: Before) -> bool {
        let since = |last: Option<&u64>, before| last.is_some_and(|last| *last > before);
        since(self.released.get(conversation), before.releases)
            || since(self.changed.get(conversation), before.changes)
    }

    fn knows(&mut self, conversation: &str, until: u64) {
        if self
            .known
            .get(conversation)
            .is_none_or(|known| *known < until)
        {
            self.known.insert(conversation.to_owned(), until);
        }
    }

    /// The mode `conversation` is to have no more than where its process
    /// doesn't take the narrower one its record names.
    fn falls_back_to(&self, conversation: &str) -> Option<&str> {
        let offer = self.offered.get(conversation)?;
        let owed = self.owed.get(conversation)?;
        let had = owed.process.as_ref().is_some_and(|process| process.had);
        (!had && offer.instead.as_ref() == Some(&owed.mode)).then_some(offer.mode.as_str())
    }

    /// It is to have no more than that from here on.
    fn falls_back(&mut self, conversation: &str) -> Option<String> {
        let mode = self.falls_back_to(conversation)?.to_owned();
        let owed = Owed {
            mode: mode.clone(),
            recorded: false,
            most: true,
            kept_by: KeptBy::Choice,
            process: None,
        };
        self.owed.insert(conversation.to_owned(), owed);
        self.offered.remove(conversation);
        Some(mode)
    }

    /// What is to be saved of `conversation`.
    fn rows_of(&self, conversation: &str) -> impl Iterator<Item = (String, String)> {
        let owed = self.owed.get(conversation).map(|owed| {
            let before = match (owed.recorded, owed.most) {
                (true, _) => RECORDED,
                (false, true) => MOST,
                (false, false) => "",
            };
            (before, owed.mode.clone())
        });
        let confirmed = self.confirmed.get(conversation);
        let confirmed =
            confirmed.map(|confirmed| (confirmed.origin.prefix(), confirmed.mode.clone()));
        let to_do = self.to_do.get(conversation);
        let to_do = to_do
            .filter(|to_do| !to_do.left.is_empty())
            .map(|to_do| (TO_DO, to_do.left.clone()));
        // Without a mode beside it there is nothing to compare it with.
        let compared = owed.is_some() || confirmed.is_some();
        let known = self.known.get(conversation).filter(|_| compared);
        let known = known.map(|until| (KNOWN, until.to_string()));
        [owed, confirmed, to_do, known]
            .into_iter()
            .flatten()
            .map(move |(before, value)| (format!("{before}{conversation}"), value))
    }

    /// All that is to be saved.
    fn rows(&self) -> Modes {
        let owed = self.owed.keys();
        let conversations: BTreeSet<_> = owed
            .chain(self.confirmed.keys())
            .chain(self.to_do.keys())
            .collect();
        let rows = conversations.into_iter();
        rows.flat_map(|conversation| self.rows_of(conversation))
            .collect()
    }

    /// Whether [`Self::rows`] are others than those saved. That looks only at
    /// the conversations something was noted of since, as there can be
    /// thousands of others.
    fn has_unsaved(&mut self) -> bool {
        let changed = |conversation: &String| {
            let rows: Modes = self.rows_of(conversation).collect();
            let was = SAVED_AS.iter().filter(|before| {
                let row = format!("{before}{conversation}");
                self.saved.contains_key(&row)
            });
            let same = |(row, mode): (&String, &String)| self.saved.get(row) == Some(mode);
            was.count() != rows.len() || !rows.iter().all(same)
        };
        let unsaved = self.loaded
            || self
                .owed
                .unsaved()
                .chain(self.confirmed.unsaved())
                .chain(self.to_do.unsaved())
                .chain(self.known.unsaved())
                .any(changed);
        if !unsaved {
            self.is_saved();
        }
        unsaved
    }

    /// Nothing was noted since what is saved.
    fn is_saved(&mut self) {
        self.loaded = false;
        self.owed.saved();
        self.confirmed.saved();
        self.to_do.saved();
        self.known.saved();
    }

    fn offers_to_next(&self, conversation: &str) -> bool {
        let owed = self.owed.get(conversation);
        self.offered.contains_key(conversation) && owed.is_some_and(|owed| owed.process.is_none())
    }

    fn forks_with_less(&self, conversation: &str) -> bool {
        let fork = self.forks.get(conversation);
        fork.is_some_and(|fork| fork.permission_mode.is_none() && !fork.confirmed)
            && !self.chosen.contains_key(conversation)
    }

    /// Whether `mode` is what the record of `conversation` named, and not what
    /// the person chose since. The row says so by itself: one that they chose
    /// or that it started in is owed like any other.
    fn is_recorded(&self, conversation: &str, mode: &str) -> bool {
        let chosen = self.chosen.get(conversation);
        let owed = self.owed.get(conversation);
        chosen.is_none_or(|chosen| chosen != mode)
            && owed.is_some_and(|owed| owed.recorded && owed.mode == mode)
    }
}

impl OwedModes {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Holds the mode of `conversation`. `None` where someone else still does
    /// after `patience`. The caller holds neither the registry nor the host.
    pub(super) fn hold(self: &Arc<Self>, conversation: &str, patience: Duration) -> Option<Held> {
        let (mut state, _) = self
            .released
            .wait_timeout_while(self.state(), patience, |state| {
                state.held.contains(conversation)
            })
            .unwrap_or_else(|p| p.into_inner());
        state.held.insert(conversation.to_owned()).then(|| Held {
            modes: Arc::clone(self),
            conversation: conversation.to_owned(),
        })
    }

    /// Waits until nobody holds the mode of `conversation`, for at most
    /// `patience`. Not where it [leaves](Held::leaves) its process, as who moves
    /// it holds that to the end. The caller holds neither the registry nor the
    /// host.
    pub(super) fn wait_for(&self, conversation: &str, patience: Duration) {
        let held = |state: &mut State| {
            state.held.contains(conversation) && !state.leaves.contains_key(conversation)
        };
        drop(
            self.released
                .wait_timeout_while(self.state(), patience, held),
        );
    }

    /// Whether someone holds the mode of `conversation` now.
    pub(super) fn is_held(&self, conversation: &str) -> bool {
        self.state().held.contains(conversation)
    }

    /// What a look that begins now goes by.
    pub(super) fn before(&self) -> Before {
        let state = self.state();
        Before {
            releases: state.releases,
            changes: state.changes,
        }
    }

    /// How often someone let go of a mode so far.
    pub(super) fn releases(&self) -> u64 {
        self.state().releases
    }

    /// Whether someone may have held the mode of `conversation` at any time
    /// since there were that many [`releases`](Self::releases).
    pub(super) fn may_have_been_held(&self, conversation: &str, releases: u64) -> bool {
        let state = self.state();
        let released = state.released.get(conversation);
        state.held.contains(conversation) || released.is_some_and(|last| *last > releases)
    }

    /// Takes up what an earlier daemon, or an earlier connection, saved in
    /// `registry`.
    pub(in crate::host) fn load(&self, registry: &Registry) -> Result<(), String> {
        let saved = registry.owed_modes()?;
        let mut state = self.state();
        for (row, mode) in &saved {
            if let Some(conversation) = row.strip_prefix(TO_DO) {
                state.to_do.load(conversation, || ToDo {
                    by: None,
                    left: mode.clone(),
                });
                continue;
            }
            if let Some(conversation) = row.strip_prefix(KNOWN) {
                if let Ok(until) = mode.parse() {
                    state.knows(conversation, until);
                }
                continue;
            }
            let confirmed = Origin::ALL
                .into_iter()
                .find_map(|origin| Some((origin, row.strip_prefix(origin.prefix())?)));
            if let Some((origin, conversation)) = confirmed {
                // What the person chose since they opened it is newer.
                if !state.chosen.contains_key(conversation) {
                    state.confirmed.load(conversation, || Confirmed {
                        mode: mode.clone(),
                        origin,
                    });
                }
                continue;
            }
            let recorded = row.strip_prefix(RECORDED);
            let most = row.strip_prefix(MOST);
            let conversation = recorded.or(most).unwrap_or(row);
            state.owed.load(conversation, || Owed {
                mode: mode.clone(),
                recorded: recorded.is_some(),
                most: most.is_some(),
                kept_by: KeptBy::EarlierDaemon,
                process: None,
            });
        }
        state.saved = saved;
        state.loaded = true;
        Ok(())
    }

    /// Knows only what `registry` has, as the next daemon does.
    #[cfg(test)]
    pub(in crate::host) fn start_again(&self, registry: &Registry) {
        *self.state() = State::default();
        self.load(registry).unwrap();
    }

    /// Whether there is anything to look at in the processes there are.
    pub(super) fn any(&self) -> bool {
        let state = self.state();
        !state.owed.is_empty()
            || !state.offered.is_empty()
            || state.forks.keys().any(|fork| state.forks_with_less(fork))
    }

    /// Codex made `fork`. Its process is to have the mode of the chat it was
    /// made from, also where Codex took that already, and to finish what is
    /// left. Where no mode stands for what that chat may do, and Codex didn't
    /// give the fork the same, it gets the one that allows least. Returns
    /// whether that is new: the fork can have been opened since.
    pub(super) fn forked(&self, fork: &ForkMade) -> bool {
        let mut state = self.state();
        if state.forks.get(&fork.id) == Some(fork) {
            return false;
        }
        let least = || (!fork.confirmed).then(|| "readOnly".to_owned());
        match fork.permission_mode.clone().or_else(least) {
            Some(mode) => {
                let owed = Owed {
                    mode,
                    recorded: false,
                    most: false,
                    kept_by: KeptBy::Choice,
                    process: None,
                };
                state.owed.insert(fork.id.clone(), owed);
            }
            None => {
                state.owed.remove(&fork.id);
            }
        }
        let to_do = ToDo {
            by: None,
            left: fork.left_to_do.clone(),
        };
        state.to_do.insert(fork.id.clone(), to_do);
        // What its record begins with isn't counted as chosen, however it is
        // dated. What is chosen for it from here on is.
        state.knows(&fork.id, super::now());
        state.forks.insert(fork.id.clone(), fork.clone());
        true
    }

    /// Whether `conversation` is a fork that couldn't get what the chat it was
    /// made from may do, and nobody chose a mode for it since.
    pub(super) fn forks_with_less(&self, conversation: &str) -> bool {
        self.state().forks_with_less(conversation)
    }

    /// The mode of `conversation` changed only as cagents knew `until` then.
    pub(super) fn knows(&self, conversation: &str, until: u64) {
        self.state().knows(conversation, until);
    }

    /// Until when that was so. Zero where nothing is known.
    pub(super) fn known(&self, conversation: &str) -> u64 {
        let state = self.state();
        state.known.get(conversation).copied().unwrap_or_default()
    }

    /// The mode that `conversation` lost to one its record names.
    pub(super) fn offered(&self, conversation: &str) -> Option<Offer> {
        self.state().offered.get(conversation).cloned()
    }

    /// Whether that is still to be said in the next process, which hasn't been
    /// opened yet.
    pub(super) fn offers_to_next(&self, conversation: &str) -> bool {
        self.state().offers_to_next(conversation)
    }

    /// That was said where it happened, and not in the next process.
    pub(super) fn offers_nothing(&self, conversation: &str) {
        let mut state = self.state();
        if !state.offers_to_next(conversation) {
            state.offered.remove(conversation);
        }
    }

    /// The process of `conversation` didn't take the narrower mode its record
    /// names. So the one that was kept is the most it is to have, rather than
    /// what the process opened in. False where there is none, or it had the
    /// narrower one.
    pub(super) fn falls_back(&self, conversation: &str) -> bool {
        let mut state = self.state();
        !state.leaves.contains_key(conversation) && state.falls_back(conversation).is_some()
    }

    /// Whether the mode kept for `conversation` is only the most it is to have.
    pub(super) fn is_most(&self, conversation: &str) -> bool {
        let state = self.state();
        state.owed.get(conversation).is_some_and(|owed| owed.most)
    }

    /// The mode kept for `conversation`, where it is only the most it may have.
    pub(super) fn most(&self, conversation: &str) -> Option<String> {
        let state = self.state();
        let owed = state.owed.get(conversation).filter(|owed| owed.most)?;
        Some(owed.mode.clone())
    }

    /// The mode kept for the next process of `conversation`, whether or not
    /// this one has it.
    pub(super) fn kept(&self, conversation: &str) -> Option<String> {
        let state = self.state();
        state.owed.get(conversation).map(|owed| owed.mode.clone())
    }

    /// The mode `conversation` is still to be given. None once its process
    /// had it, or goes on without.
    pub(in crate::host) fn get(&self, conversation: &str) -> Option<String> {
        self.state()
            .owed
            .get(conversation)
            .filter(|owed| {
                let process = owed.process.as_ref();
                process.is_none_or(|process| !process.goes_on())
            })
            .map(|owed| owed.mode.clone())
    }

    /// Whether `conversation` is still to be given its mode, or goes on without
    /// that or one that was kept before.
    pub(super) fn is_missed(&self, conversation: &str) -> bool {
        let state = self.state();
        let owed = state.owed.get(conversation);
        owed.is_some_and(|owed| {
            let process = owed.process.as_ref();
            process.is_none_or(|process| !process.had || process.let_go)
        }) || state.offered.contains_key(conversation)
            || state.forks_with_less(conversation)
    }

    /// The mode `conversation` goes on without in the process it has, though
    /// the next one is to be given it.
    pub(super) fn let_go(&self, conversation: &str) -> Option<String> {
        let state = self.state();
        let owed = state.owed.get(conversation)?;
        let process = owed.process.as_ref()?;
        process.let_go.then(|| owed.mode.clone())
    }

    /// Has `conversation` go on in the process `instance`, which has the mode
    /// `shown`, without the one it is to have, if it `goes_on_without` that. The
    /// process had its time to take it. False where nothing was let go.
    pub(super) fn lets_go(
        &self,
        conversation: &str,
        instance: Uuid,
        shown: &str,
        goes_on_without: impl Fn(&str) -> bool,
    ) -> bool {
        let mut state = self.state();
        if state.leaves.contains_key(conversation) {
            return false;
        }
        let Some(owed) = state.owed.get_mut(conversation) else {
            return false;
        };
        let lets_go = goes_on_without(&owed.mode);
        let process = owed.running(instance);
        let lets_go = lets_go && !process.goes_on() && process.wider_since.is_none();
        if lets_go {
            process.lets_go(shown);
        }
        lets_go
    }

    /// The mode `conversation` is to have where its process, which had that,
    /// shows `mode` only because an earlier choice arrived late.
    pub(super) fn overtaken(
        &self,
        conversation: &str,
        mode: &str,
        same: &dyn Fn(&str, &str) -> bool,
        within: &dyn Fn(&str, &str) -> bool,
    ) -> Option<String> {
        let state = self.state();
        let owed = state.owed.get(conversation)?;
        let process = owed.process.as_ref()?;
        process
            .is_overtaken(&owed.mode, mode, same, within)
            .then(|| owed.mode.clone())
    }

    /// Whether `conversation` is on its way to the process `instance`, which
    /// is still to be given the settings it had.
    pub(super) fn arrives(&self, conversation: &str, instance: Uuid) -> bool {
        let state = self.state();
        let left = state.leaves.get(conversation);
        left.is_some_and(|left| *left != instance)
    }

    /// The mode the process `instance` of `conversation` doesn't take, though
    /// it was told more than once. One that only the provider's record named
    /// is dropped instead of waited for.
    pub(super) fn untaken(&self, conversation: &str, instance: Uuid) -> Option<String> {
        let state = self.state();
        let owed = state.owed.get(conversation)?;
        let process = owed.process.as_ref()?;
        let untaken = process.instance == instance
            && !owed.recorded
            && !process.goes_on()
            && process.wider_since.is_none()
            && process.tries >= UNTAKEN;
        untaken.then(|| owed.mode.clone())
    }

    /// All that is noted of `conversation`, to [put back](Self::put_back).
    pub(super) fn row(&self, conversation: &str) -> Option<Owed> {
        self.state().owed.get(conversation).cloned()
    }

    pub(super) fn put_back(&self, conversation: &str, row: Option<Owed>) {
        let mut state = self.state();
        match row {
            Some(row) => state.owed.insert(conversation.into(), row),
            None => state.owed.remove(conversation),
        };
    }

    /// Whether the mode kept for `conversation` is one that only its provider's
    /// own record named, so nobody is known to have chosen it.
    pub(super) fn is_recorded(&self, conversation: &str) -> bool {
        let state = self.state();
        state
            .owed
            .get(conversation)
            .is_some_and(|owed| owed.recorded)
    }

    /// Whether what the process `instance` of `conversation` refuses counts. It
    /// was told its mode at rest, and has yet to have it. One that only the
    /// record names it can be told and let go by itself.
    pub(super) fn is_unanswered(&self, conversation: &str, instance: Uuid) -> bool {
        let state = self.state();
        let owed = state.owed.get(conversation);
        owed.is_some_and(|owed| {
            let process = owed.process.as_ref();
            let had = process.is_some_and(|process| process.instance == instance && process.had);
            owed.recorded && !had || owed.unanswered(instance).is_some()
        })
    }

    /// The process `instance` of `conversation` was told its mode while it
    /// rested. The first time counts. What it refused before can be `stale`.
    pub(super) fn asks_at_rest(&self, conversation: &str, instance: Uuid, stale: bool) {
        let mut state = self.state();
        let owed = state.owed.get_mut(conversation);
        if let Some(process) = owed.and_then(|owed| owed.process.as_mut())
            && process.instance == instance
            && process.asked.is_none()
        {
            process.asked = Some(Instant::now());
            process.stale = stale;
            process.told_in_turn = false;
        }
    }

    /// The process `instance` of `conversation` was told its mode during a turn.
    /// It can refuse that then and take it at rest, so its answer doesn't count.
    pub(super) fn asks_in_turn(&self, conversation: &str, instance: Uuid) {
        let mut state = self.state();
        let owed = state.owed.get_mut(conversation);
        if let Some(process) = owed.and_then(|owed| owed.process.as_mut())
            && process.instance == instance
        {
            process.told_in_turn = true;
        }
    }

    /// Lets go of a mode that nobody is known to have chosen, since a message
    /// can't wait for it any longer. False where another is owed, or where the
    /// conversation is on its way to another process.
    pub(super) fn waits_no_longer(&self, conversation: &str) -> bool {
        let mut state = self.state();
        let lets_go = !state.leaves.contains_key(conversation)
            && state.owed.get(conversation).is_some_and(|owed| {
                owed.recorded && owed.process.as_ref().is_none_or(|process| !process.had)
            });
        lets_go && state.owed.remove(conversation).is_some()
    }

    /// Notes that `conversation` is owed `mode`, or nothing.
    pub(super) fn note(&self, conversation: &str, mode: Option<&str>) {
        let row = mode.map(|mode| Owed {
            mode: mode.to_owned(),
            recorded: self.state().is_recorded(conversation, mode),
            most: false,
            kept_by: KeptBy::Choice,
            process: None,
        });
        self.put_back(conversation, row);
    }

    /// Notes that `conversation` is owed `mode`, which only its provider's own
    /// record names.
    fn note_recorded(&self, conversation: &str, mode: &str) {
        let row = Owed {
            mode: mode.to_owned(),
            recorded: true,
            most: false,
            kept_by: KeptBy::Choice,
            process: None,
        };
        self.put_back(conversation, Some(row));
    }

    /// `conversation` started in `mode`, whoever started it, which counts as
    /// chosen until the person chooses another. False while they may be about
    /// to.
    pub(super) fn starts(&self, conversation: &str, mode: &str) -> bool {
        let mut state = self.state();
        if state.held.contains(conversation) {
            return false;
        }
        if !state.chosen.contains_key(conversation) && !state.confirmed.contains_key(conversation) {
            let started = Confirmed {
                mode: mode.to_owned(),
                origin: Origin::Started,
            };
            state.confirmed.insert(conversation.to_owned(), started);
        }
        true
    }

    /// `conversation` goes to another account, whose configuration can name
    /// another mode than the one it started in. The mode it `left` doesn't go
    /// along, where there is one.
    pub(super) fn moves(&self, conversation: &str, left: Option<String>) {
        let mut state = self.state();
        if let Some(confirmed) = state.confirmed.get_mut(conversation)
            && confirmed.origin == Origin::Started
        {
            confirmed.origin = Origin::Moved;
        }
        if let Some(left) = left {
            state.left.insert(conversation.to_owned(), left);
        }
    }

    /// The other account has `conversation` now, or couldn't be given it.
    pub(super) fn moved(&self, conversation: &str) {
        self.state().left.remove(conversation);
    }

    /// The mode `conversation` loses as it goes to another account.
    pub(super) fn left(&self, conversation: &str) -> Option<String> {
        self.state().left.get(conversation).cloned()
    }

    /// The mode `conversation` started in on another account than it has now,
    /// where that still counts.
    pub(super) fn started_elsewhere(&self, conversation: &str) -> Option<String> {
        let state = self.state();
        let confirmed = state.confirmed.get(conversation)?;
        (confirmed.origin == Origin::Moved).then(|| confirmed.mode.clone())
    }

    /// The mode of `conversation` can change unseen, so the one it started in
    /// no longer counts. Returns whether one did.
    pub(super) fn forget_start(&self, conversation: &str) -> bool {
        let mut state = self.state();
        let started = state
            .confirmed
            .get(conversation)
            .is_some_and(|confirmed| confirmed.origin != Origin::Chosen);
        started && state.confirmed.remove(conversation).is_some()
    }

    /// The process `instance` of `conversation` has `left` for the next one, or
    /// nothing where that is empty. One that no longer `runs` says nothing new
    /// once another has spoken. Returns whether that changed.
    pub(super) fn leaves_to_do(
        &self,
        conversation: &str,
        instance: Uuid,
        runs: bool,
        left: &str,
    ) -> bool {
        let mut state = self.state();
        let before = state.to_do.get(conversation);
        if !runs && before.is_some_and(|before| before.by.is_some_and(|by| by != instance)) {
            return false;
        }
        let changed = before.map_or("", |before| &before.left) != left;
        let to_do = ToDo {
            by: Some(instance),
            left: left.to_owned(),
        };
        state.to_do.insert(conversation.to_owned(), to_do);
        changed
    }

    /// What the next process of `conversation` has to finish.
    pub(super) fn to_do(&self, conversation: &str) -> Option<String> {
        let state = self.state();
        let to_do = state.to_do.get(conversation)?;
        (!to_do.left.is_empty()).then(|| to_do.left.clone())
    }

    /// The goal of `conversation` can change unseen, and so can whether it is
    /// archived. So the next process neither sets that goal going nor brings the
    /// conversation back. Returns whether it was to.
    pub(super) fn forget_goal(&self, conversation: &str) -> bool {
        let mut state = self.state();
        let Some(to_do) = state.to_do.get_mut(conversation) else {
            return false;
        };
        let Ok(mut left) = serde_json::from_str::<serde_json::Value>(&to_do.left) else {
            return false;
        };
        let unarchives = left
            .as_object_mut()
            .is_some_and(|left| left.remove("unarchive").is_some());
        if !unarchives && !left["goal"].is_object() {
            return false;
        }
        left["goal"] = serde_json::Value::Null;
        to_do.left = match left["profile"].is_object() {
            true => left.to_string(),
            false => String::new(),
        };
        true
    }

    /// Whether the person chose a mode for `conversation` that `is` this one,
    /// or it started in that.
    pub(in crate::host) fn chose(&self, conversation: &str, is: impl Fn(&str) -> bool) -> bool {
        let state = self.state();
        let chosen = state.chosen.get(conversation);
        let confirmed = state.confirmed.get(conversation);
        chosen.is_some_and(|mode| is(mode))
            || confirmed.is_some_and(|confirmed| is(&confirmed.mode))
            || state
                .owed
                .get(conversation)
                .is_some_and(|owed| is(&owed.mode))
    }

    /// The last process of `conversation` ended in a mode, which `is` this
    /// one. Where that is another than the person chose, their choice is over.
    pub(super) fn ended_in(&self, conversation: &str, is: impl Fn(&str) -> bool) {
        let mut state = self.state();
        if !state.held.contains(conversation)
            && !state.owed.contains_key(conversation)
            && state
                .confirmed
                .get(conversation)
                .is_some_and(|confirmed| !is(&confirmed.mode))
        {
            state.confirmed.remove(conversation);
        }
    }

    /// Whether the person chose another mode for `conversation` since the one
    /// that `is` meant.
    pub(super) fn chose_another(&self, conversation: &str, is: impl Fn(&str) -> bool) -> bool {
        let state = self.state();
        state.chosen.get(conversation).is_some_and(|mode| !is(mode))
    }

    /// The mode a process of `conversation` had that counts as chosen.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn confirmed(&self, conversation: &str) -> Option<String> {
        let state = self.state();
        let confirmed = state.confirmed.get(conversation)?;
        Some(confirmed.mode.clone())
    }

    /// Whether the mode kept for `conversation` can be
    /// [older](Owed::is_from_before) than the one its process has.
    pub(super) fn is_from_before(&self, conversation: &str) -> bool {
        let state = self.state();
        let owed = state.owed.get(conversation);
        owed.is_some_and(Owed::is_from_before)
    }

    /// The process `instance` that `conversation` has now, if anything is
    /// noted of it there.
    pub(super) fn is_in(&self, conversation: &str, instance: Uuid) -> bool {
        self.state()
            .owed
            .get(conversation)
            .and_then(|owed| owed.process.as_ref())
            .is_some_and(|process| process.instance == instance)
    }

    /// Whether it has yet to be noted that the process `instance` of
    /// `conversation` has the wider mode the person chose there.
    pub(super) fn awaits_wider(&self, conversation: &str, instance: Uuid) -> bool {
        let state = self.state();
        let owed = state.owed.get(conversation);
        owed.and_then(|owed| owed.process.as_ref())
            .is_some_and(|process| process.instance == instance && process.wider.is_some())
    }

    /// `conversation` gets another process, which has yet to be given what it
    /// is owed.
    pub(super) fn opens(&self, conversation: &str) {
        if let Some(owed) = self.state().owed.get_mut(conversation) {
            owed.process = None;
            if owed.kept_by == KeptBy::EarlierDaemon {
                owed.kept_by = KeptBy::Choice;
            }
        }
    }

    /// The process `instance` of `conversation` is ready in `mode`, and about to
    /// be told the one it is owed. A narrower one than either is a choice from
    /// here on.
    /// Returns the last one it showed that nobody chose, where that is known.
    pub(super) fn opened_in(
        &self,
        conversation: &str,
        instance: Uuid,
        mode: &str,
    ) -> Option<String> {
        let mut state = self.state();
        let process = state.owed.get_mut(conversation)?.running(instance);
        let unchosen = process.unchosen.get_or_insert_with(|| mode.to_owned());
        Some(unchosen.clone())
    }

    /// The mode kept for `conversation` is no more than `mode` from here on.
    pub(super) fn limits(&self, conversation: &str, mode: String) {
        if let Some(owed) = self.state().owed.get_mut(conversation) {
            owed.mode = mode;
        }
    }

    /// `conversation` runs in `chat`'s process `instance`. What was noted of
    /// it before its provider named it is kept under `chat`. A process that
    /// begins another conversation, as one that is cleared does, takes its
    /// mode along.
    pub(super) fn named(&self, conversation: &str, chat: &str, instance: Uuid) {
        let mut state = self.state();
        if !state.held.contains(chat)
            && let Some(confirmed) = state.confirmed.remove(chat)
        {
            state.confirmed.insert(conversation.into(), confirmed);
        }
        if state.owed.contains_key(conversation) || state.held.contains(chat) {
            return;
        }
        if let Some(owed) = state.owed.remove(chat) {
            state.owed.insert(conversation.into(), owed);
            return;
        }
        let ran = |owed: &Owed| {
            let process = owed.process.as_ref();
            process.is_some_and(|process| process.instance == instance)
        };
        // No process of an earlier daemon is noted, so none of those rows ran.
        let before = state
            .owed
            .ours()
            .find(|(name, owed)| !state.held.contains(*name) && ran(owed))
            .map(|(name, _)| name.clone());
        if let Some(before) = before
            && let Some(before) = state.owed.get_mut(&before)
        {
            let taken = before.clone();
            before.process = None;
            state.owed.insert(conversation.into(), taken);
        }
    }

    /// Whether `process` changed to `mode` because someone chose it elsewhere,
    /// as in a terminal of the same conversation. That is newer than what is
    /// `owed`, so it counts instead. A process can go to a wider one by itself,
    /// so that counts only once it had its time to take the one owed. Where no
    /// look noted what it had before, only a narrower one counts, unless an
    /// earlier choice can still have asked for that.
    fn chosen_elsewhere(process: &Process, owed: &str, mode: &str, shown: &Shown<'_>) -> bool {
        let Some(unchosen) = process.unchosen.as_deref() else {
            let chosen_in = process.chosen_in.as_deref();
            return chosen_in.is_some_and(|before| !(shown.same)(before, mode))
                && (shown.within)(mode, owed)
                && !process.reports_late(mode, shown.same);
        };
        !(shown.same)(unchosen, mode)
            && ((shown.within)(mode, owed)
                || (!process.reports_late(mode, shown.same)
                    && process
                        .told
                        .map_or(process.let_go, |told| told.elapsed() >= TOLD_LATELY)))
    }

    /// Whether the process went on to `mode` from the one `owed` before that was
    /// heard of. One it refused is still to be given to the next process, and one
    /// that allows more than that starts in was never had.
    fn went_on(owed: &Owed, mode: &str, shown: &Shown<'_>) -> bool {
        let refused = shown.refused;
        owed.is_from_before()
            && !owed.most
            && !refused.is_some_and(|refused| (shown.same)(refused, &owed.mode))
            && (shown.outlasts)(&owed.mode)
            && (shown.within)(mode, &owed.mode)
    }

    /// Looks at the process of `conversation` as `shown`. Returns the mode it
    /// still has to be given before anything begins a turn there, and whether
    /// that changed. Nothing is noted unless what it shows `counts`, nor while
    /// someone holds the mode, since they may be about to give the conversation
    /// another process. `None` where what counts was read before someone let go
    /// of the mode, or before another look changed what is noted: it can be older
    /// than that, so it is to be read again.
    pub(super) fn shows(
        &self,
        conversation: &str,
        shown: &Shown<'_>,
        counts: bool,
    ) -> Option<(Option<String>, bool)> {
        let mut state = self.state();
        let names = [conversation, shown.chat];
        let settles = counts && !names.iter().any(|name| state.held.contains(*name));
        if settles && names.iter().any(|name| state.is_newer(name, shown.before)) {
            return None;
        }
        let noted = state.owed.get(conversation).cloned();
        let answer = Self::noting(&mut state, conversation, shown, counts, settles);
        if state.owed.get(conversation) != noted.as_ref() {
            state.changes += 1;
            let change = state.changes;
            state.changed.insert(conversation.to_owned(), change);
        }
        Some(answer)
    }

    /// As [`Self::shows`], noting what it shows where that `settles` the mode.
    fn noting(
        state: &mut State,
        conversation: &str,
        shown: &Shown<'_>,
        counts: bool,
        settles: bool,
    ) -> (Option<String>, bool) {
        let arrives = state
            .leaves
            .get(conversation)
            .is_some_and(|left| *left != shown.instance);
        let falls_back = state.falls_back_to(conversation).is_some();
        let Some(owed) = state.owed.get_mut(conversation) else {
            return (None, false);
        };
        if settles && let Some(process) = &mut owed.process {
            if shown.turn.is_some() {
                process.asked = None;
            }
            process.stale &= shown.refused.is_some();
        }
        let process = owed
            .process
            .as_ref()
            .filter(|process| process.instance == shown.instance);
        let had = process.is_some_and(|process| process.had);
        if arrives && !had {
            return (Some(owed.mode.clone()), false);
        }
        // It goes on without the mode only while it has one known to allow less.
        let let_go = process.is_some_and(|process| process.let_go);
        let lets_go = let_go && (shown.goes_on_without)(&owed.mode);
        // A turn the person chose the mode in goes on, though not one the
        // provider would begin next without it.
        let goes_on = process.is_some_and(|process| {
            process.turn.is_some()
                && process.turn == shown.turn
                && (!process.refused || shown.joins_turn)
        }) || lets_go
            // Nor does one it already runs wait for a mode that allows more.
            || shown.turn.is_some() && shown.joins_turn && (shown.goes_on_without)(&owed.mode);
        let wider = process.and_then(|process| process.wider.as_deref());
        let is_wider = |mode: &str| wider.is_some_and(|wider| (shown.same)(mode, wider));
        let is_owed = |mode: &str| {
            (shown.same)(mode, &owed.mode)
                || is_wider(mode)
                || counts && Self::went_on(owed, mode, shown)
                || process
                    .is_some_and(|process| Self::chosen_elsewhere(process, &owed.mode, mode, shown))
        };
        if let Some(next) = shown.next {
            // Where the process took the mode, it sees to what begins in it.
            // What it took is noted once it is in force.
            return (
                (!had && !is_owed(next) && !goes_on).then(|| owed.mode.clone()),
                false,
            );
        }
        // Once it was told the most it is to have, that is the one it has.
        let told = |process: &Process| process.told.is_some();
        let has_most = || {
            shown
                .mode
                .is_some_and(|mode| (shown.same)(mode, &owed.mode))
        };
        if owed.most
            && (shown.stays_within)(&owed.mode)
            && !(process.is_some_and(told) && has_most())
            // What the person chose there since counts instead.
            && !shown.mode.is_some_and(is_wider)
        {
            let noted = settles && !had;
            if noted {
                owed.running(shown.instance).had = true;
            }
            return (None, noted);
        }
        let overtaken = process.zip(shown.mode).is_some_and(|(process, mode)| {
            process.is_overtaken(&owed.mode, mode, shown.same, shown.within)
        });
        if overtaken {
            let still = owed.mode.clone();
            if settles {
                let process = owed.running(shown.instance);
                process.had = false;
                process.turn = shown.turn;
                process.anew();
            }
            return (shown.turn.is_none().then_some(still), false);
        }
        let Some(mode) = shown.mode.filter(|mode| had || is_owed(mode)) else {
            // A turn can have begun since the process let go of one that only the
            // record names. Told again, that would pass for a choice.
            let answers = process.is_none_or(|process| !process.told_in_turn && !process.stale);
            let refused = shown.refused.filter(|_| owed.recorded && !had && answers);
            let let_go_there = refused.is_some_and(|mode| (shown.same)(mode, &owed.mode));
            if settles && (let_go_there || owed.is_untaken(shown)) {
                if owed.recorded {
                    state.owed.remove(conversation);
                    return (None, true);
                }
                if (shown.goes_on_without)(&owed.mode) {
                    let process = owed.running(shown.instance);
                    match shown.mode {
                        Some(mode) => process.lets_go(mode),
                        None => process.let_go = true,
                    }
                    return (None, true);
                }
                if falls_back {
                    let kept = state.falls_back(conversation);
                    return (kept.filter(|kept| !(shown.stays_within)(kept)), true);
                }
            }
            let still = (!had && !goes_on).then(|| owed.mode.clone());
            if settles && let Some(mode) = shown.mode {
                let process = owed.running(shown.instance);
                // However long it goes on to show that, it is no choice.
                process.unchosen = Some(mode.to_owned());
            }
            let asks_again = settles && let_go && !lets_go;
            if asks_again {
                let process = owed.running(shown.instance);
                process.let_go = false;
                process.anew();
            }
            return (still, asks_again);
        };
        // The person can choose the mode that is kept already.
        let chosen = is_wider(mode);
        let changed = settles && (!had || chosen || !(shown.same)(mode, &owed.mode));
        if changed {
            if chosen || owed.kept_by == KeptBy::EarlierDaemon {
                owed.kept_by = KeptBy::Choice;
            }
            let stays = match owed.kept_by {
                KeptBy::Process => (shown.starts_in_more)(mode),
                _ => (shown.outlasts)(mode),
            };
            if stays {
                let process = owed.running(shown.instance);
                *process = Process {
                    had: true,
                    earlier: std::mem::take(&mut process.earlier),
                    told: process.told,
                    ..Process::new(shown.instance)
                };
                owed.recorded &= !chosen && (shown.same)(mode, &owed.mode);
                owed.most = false;
                owed.mode = mode.to_owned();
            } else {
                state.owed.remove(conversation);
            }
        }
        (None, changed)
    }

    /// Whether the process `instance` is to be told the mode `conversation`
    /// is owed now, which it then was. Sooner where something is to be `sent`
    /// there. Not while a wider choice is on its way.
    pub(super) fn tells(&self, conversation: &str, instance: Uuid, sent: bool) -> bool {
        let mut state = self.state();
        let Some(owed) = state.owed.get_mut(conversation) else {
            return false;
        };
        let process = owed.running(instance);
        let due = process.told_again_in().is_zero()
            || sent
                && process
                    .tried
                    .is_none_or(|tried| tried.elapsed() >= TOLD_AGAIN);
        let tells = process.wider_since.is_none() && due;
        if tells {
            let now = Some(Instant::now());
            process.told = now;
            process.tried = now;
            process.tries = process.tries.saturating_add(1);
        }
        tells
    }

    /// What there is to look at in the process `instance` of `conversation`,
    /// whose last turn is `turn`, and how soon to look again where nothing
    /// tells of it. One that is `shared` with a terminal can change at rest
    /// too.
    pub(super) fn look(
        &self,
        conversation: &str,
        instance: Uuid,
        turn: (u64, bool),
        shared: bool,
    ) -> (Look, Option<Duration>) {
        let mut state = self.state();
        let held = state.held.contains(conversation);
        let Some(owed) = state.owed.get_mut(conversation) else {
            return (Look::Nothing, None);
        };
        let process = owed.running(instance);
        if held && process.goes_on() {
            // What it changed to is noted only once nobody holds it.
            return (Look::Follow, Some(TOLD_AGAIN));
        }
        let before = process.seen.replace(turn);
        if turn.1 {
            // Its end is told.
            return (Look::Follow, None);
        }
        if process.goes_on() {
            // One at rest since the last look changes nothing by itself, unless
            // a wider mode is still on its way there.
            return match before == Some(turn) && !shared && process.wider.is_none() {
                true => (Look::Nothing, None),
                false => (Look::Follow, None),
            };
        }
        if before.is_some_and(|before| before != turn) {
            process.anew();
        }
        if let Some(since) = process.wider_since {
            let left = WIDER_ARRIVES.saturating_sub(since.elapsed());
            if !left.is_zero() {
                return (Look::Follow, Some(left));
            }
            // It still counts if it shows after all.
            process.wider_since = None;
        }
        let left = process.told_again_in();
        if left.is_zero() {
            let next = again_after(process.tries.saturating_add(1));
            return (Look::Give, Some(next));
        }
        (Look::Follow, Some(left))
    }

    /// Whether something was noted that [`Self::save`] would save.
    fn has_unsaved(&self) -> bool {
        self.state().has_unsaved()
    }

    /// Saves what was noted since the last time.
    pub(super) fn save(&self, registry: &mut Registry) -> Result<(), String> {
        let mut state = self.state();
        if !state.has_unsaved() {
            return Ok(());
        }
        let rows = state.rows();
        if rows != state.saved {
            registry.save_owed_modes(&rows)?;
            state.saved = rows;
        }
        state.is_saved();
        Ok(())
    }
}

/// [Notes](OwedModes::note) and saves that `conversation` is owed `mode`, or
/// nothing. The caller doesn't hold the registry.
pub(super) fn owe(host: &SharedHost, conversation: &str, mode: Option<&str>) -> Result<(), String> {
    host.services().owed_modes().note(conversation, mode);
    save(host)
}

/// Notes and saves that `conversation` is owed `mode`, which only its
/// provider's own record names. The caller doesn't hold the registry.
pub(super) fn owe_recorded(
    host: &SharedHost,
    conversation: &str,
    mode: &str,
) -> Result<(), String> {
    let modes = host.services().owed_modes();
    modes.note_recorded(conversation, mode);
    save(host)
}

pub(super) fn save(host: &SharedHost) -> Result<(), String> {
    // Each pass asks, and mostly nothing was noted since the last.
    if !host.services().owed_modes().has_unsaved() {
        return Ok(());
    }
    let registry = super::registry(host)?;
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    host.services().owed_modes().save(&mut registry)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: &str = "conversation";

    fn within(mode: &str, other: &str) -> bool {
        let rank = |mode: &str| {
            ["plan", "manual", "acceptEdits", "bypass"]
                .iter()
                .position(|known| *known == mode)
        };
        rank(mode) <= rank(other)
    }

    /// Looks at a process launched in `acceptEdits` before something is sent
    /// there, which `joins` the `turn` it runs or begins one. Returns the mode
    /// it is still to be given.
    fn sends(
        modes: &OwedModes,
        instance: Uuid,
        mode: Option<&str>,
        turn: Option<u64>,
        joins: bool,
    ) -> Option<String> {
        let shown = Shown {
            chat: "chat",
            before: modes.before(),
            instance,
            mode,
            next: None,
            refused: None,
            turn,
            joins_turn: joins,
            same: &|one, other| one == other,
            within: &within,
            outlasts: &|mode| !within("acceptEdits", mode),
            starts_in_more: &|mode| !within("acceptEdits", mode),
            goes_on_without: &|asked| mode.is_some_and(|mode| within(mode, asked)),
            stays_within: &|most| mode.is_some_and(|mode| within(mode, most)),
        };
        modes.shows(CHAT, &shown, true).unwrap().0
    }

    /// Looks at a process whose turn still has `mode`, while `next` counts from
    /// the one after. Returns what it is still to be given.
    fn settles(modes: &OwedModes, instance: Uuid, mode: &str, next: &str) -> Option<String> {
        let shown = Shown {
            chat: "chat",
            before: modes.before(),
            instance,
            mode: Some(mode),
            next: Some(next),
            refused: None,
            turn: Some(8),
            joins_turn: false,
            same: &|one, other| one == other,
            within: &within,
            outlasts: &|mode| !within("acceptEdits", mode),
            starts_in_more: &|mode| !within("acceptEdits", mode),
            goes_on_without: &|asked| within(mode, asked),
            stays_within: &|most| within(mode, most),
        };
        let (owed, changed) = modes.shows(CHAT, &shown, true).unwrap();
        assert!(!changed, "nothing new was chosen");
        owed
    }

    fn begins(modes: &OwedModes, instance: Uuid, mode: &str) -> Option<String> {
        sends(modes, instance, Some(mode), None, false)
    }

    fn hold(modes: &Arc<OwedModes>) -> Held {
        modes.hold(CHAT, Duration::ZERO).unwrap()
    }

    /// Tells the process, which rests, its mode.
    fn asks(modes: &OwedModes, instance: Uuid) {
        assert!(modes.tells(CHAT, instance, true));
        modes.asks_at_rest(CHAT, instance, false);
    }

    /// Looks at a process that rests in the mode it was launched in and has
    /// `refused` another. Returns the mode it is still to be given.
    fn refuses(modes: &OwedModes, instance: Uuid, refused: &str) -> Option<String> {
        refuses_in(modes, instance, "acceptEdits", refused)
    }

    /// As [`refuses`], of one that rests in `mode`.
    fn refuses_in(modes: &OwedModes, instance: Uuid, mode: &str, refused: &str) -> Option<String> {
        let shown = Shown {
            chat: "chat",
            before: modes.before(),
            instance,
            mode: Some(mode),
            next: None,
            refused: Some(refused),
            turn: None,
            joins_turn: false,
            same: &|one, other| one == other,
            within: &within,
            outlasts: &|mode| !within("acceptEdits", mode),
            starts_in_more: &|mode| !within("acceptEdits", mode),
            goes_on_without: &|asked| within(mode, asked),
            stays_within: &|most| within(mode, most),
        };
        modes.shows(CHAT, &shown, true).unwrap().0
    }

    /// The process was told its mode that long ago, the first time too.
    fn told_ago(modes: &OwedModes, ago: Duration) {
        let mut state = modes.state();
        let process = state.owed.get_mut(CHAT).unwrap().process.as_mut().unwrap();
        process.tried = Instant::now().checked_sub(ago);
        process.asked = process.asked.and(process.tried);
    }

    /// What the process changes to no longer comes from what it was told.
    fn told_long_ago(modes: &OwedModes) {
        let mut state = modes.state();
        let process = state.owed.get_mut(CHAT).unwrap().process.as_mut().unwrap();
        process.told = Instant::now().checked_sub(TOLD_LATELY * 2);
    }

    /// Its launch names no mode, so nobody can say that it allows less than
    /// `acceptEdits`, nor that it allows more.
    #[test]
    fn a_mode_nobody_chose_is_kept_only_where_the_launch_is_known_to_allow_more() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let goes_to = |mode: &str| {
            let shown = Shown {
                chat: "chat",
                before: modes.before(),
                instance: process,
                mode: Some(mode),
                next: None,
                refused: None,
                turn: None,
                joins_turn: false,
                same: &|one, other| one == other,
                within: &within,
                outlasts: &|_| true,
                starts_in_more: &|mode| within(mode, "manual"),
                goes_on_without: &|asked| within(mode, asked),
                stays_within: &|most| within(mode, most),
            };
            modes.shows(CHAT, &shown, true).unwrap();
            modes.kept(CHAT)
        };
        hold(&modes).went_to("plan", process);
        assert_eq!(goes_to("plan").as_deref(), Some("plan"));
        assert_eq!(goes_to("manual").as_deref(), Some("manual"));
        assert_eq!(goes_to("acceptEdits"), None);

        hold(&modes).has("plan", process, true, None);
        assert_eq!(goes_to("acceptEdits").as_deref(), Some("acceptEdits"));

        // Nor is one the person chose there since.
        hold(&modes).went_to("plan", process);
        hold(&modes).choose_wider("acceptEdits", process);
        assert_eq!(goes_to("acceptEdits").as_deref(), Some("acceptEdits"));
    }

    #[test]
    fn a_narrower_choice_counts_before_the_process_has_it() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        hold(&modes).choose("plan", process, None, None, None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert_eq!(
            begins(&modes, process, "acceptEdits").as_deref(),
            Some("plan")
        );
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.get(CHAT), None, "it has it");
        // The next one starts as launched.
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        modes.opens(CHAT);
        let next = Uuid::new_v4();
        assert_eq!(begins(&modes, next, "acceptEdits").as_deref(), Some("plan"));
    }

    /// The provider can begin a turn in the mode before just after it reported
    /// the one chosen, and the process then shows the earlier one again.
    #[test]
    fn an_earlier_mode_shown_again_until_the_next_turn_leaves_the_choice() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        hold(&modes).choose("plan", process, None, None, None);
        assert_eq!(settles(&modes, process, "acceptEdits", "plan"), None);
        assert_eq!(modes.get(CHAT).as_deref(), Some("plan"), "not in force yet");
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.get(CHAT), None);

        // Long after the process was told, too.
        let told = Instant::now().checked_sub(2 * TOLD_LATELY);
        if let Some(Owed {
            process: Some(process),
            ..
        }) = modes.state().owed.get_mut(CHAT)
        {
            process.told = told;
        }
        assert_eq!(settles(&modes, process, "acceptEdits", "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        // The next daemon's process starts as launched, and is given it.
        modes.opens(CHAT);
        let next = Uuid::new_v4();
        assert_eq!(begins(&modes, next, "acceptEdits").as_deref(), Some("plan"));
    }

    #[test]
    fn a_process_a_chat_arrives_in_begins_nothing_until_it_was_given_the_mode() {
        let modes = Arc::new(OwedModes::default());
        let (left, next) = (Uuid::new_v4(), Uuid::new_v4());
        let held = hold(&modes);
        held.leaves(left);
        held.owe(Some("manual"));
        assert_eq!(begins(&modes, left, "manual"), None);
        assert_eq!(begins(&modes, next, "manual").as_deref(), Some("manual"));
        held.has("manual", next, true, None);
        assert_eq!(begins(&modes, next, "manual"), None);
        // An agent plans in the turn that begins then.
        assert_eq!(begins(&modes, next, "plan"), None);
        drop(held);
        assert_eq!(begins(&modes, next, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    /// Nothing else tells of a turn that began and ended while it was held.
    #[test]
    fn a_mode_a_process_changed_to_while_it_was_held_is_kept_after_that() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let look = || modes.look(CHAT, process, (1, false), false);
        let held = hold(&modes);
        held.has("manual", process, true, None);
        let (follows, again) = look();
        assert_eq!(follows, Look::Follow);
        assert!(again.is_some());
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
        drop(held);
        assert_eq!(look().0, Look::Follow);
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    #[test]
    fn the_turn_a_mode_was_chosen_in_goes_on() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let sends = |turn, joins| sends(&modes, process, Some("acceptEdits"), turn, joins);
        hold(&modes).choose("plan", process, Some(3), None, None);
        assert_eq!(sends(Some(3), false), None);
        assert!(sends(Some(4), true).is_some(), "the next turn");
        assert!(sends(None, true).is_some(), "a steer that begins one");
        // Its provider would begin the next one without the mode.
        hold(&modes).refused();
        assert_eq!(sends(Some(3), true), None);
        assert!(sends(Some(3), false).is_some());
        // Nor is a turn let on by another choice where none was to begin.
        modes.note(CHAT, Some("plan"));
        hold(&modes).choose("manual", process, Some(5), None, None);
        assert!(sends(Some(5), true).is_some());
    }

    #[test]
    fn a_wider_choice_counts_once_the_process_shows_it() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        hold(&modes).choose("plan", process, None, None, None);
        hold(&modes).choose_wider("manual", process);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert!(
            !modes.tells(CHAT, process, true),
            "the older one isn't given"
        );
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert_eq!(begins(&modes, process, "manual"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
        // The launch allows no more than this one.
        assert_eq!(begins(&modes, process, "acceptEdits"), None);
        assert_eq!(modes.kept(CHAT), None);
    }

    /// Whoever chose it can still hold the mode as the process shows it, and
    /// nothing is noted until they let go.
    #[test]
    fn a_wider_choice_is_awaited_until_it_was_noted() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let looks = || [(); 2].map(|()| modes.look(CHAT, process, (1, false), false).0);
        hold(&modes).has("plan", process, true, None);
        assert_eq!(looks(), [Look::Follow, Look::Nothing], "it rests");

        let choosing = hold(&modes);
        choosing.choose_wider("acceptEdits", process);
        assert_eq!(begins(&modes, process, "acceptEdits"), None);
        drop(choosing);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert!(modes.awaits_wider(CHAT, process));
        assert!(!modes.awaits_wider(CHAT, Uuid::new_v4()), "not elsewhere");
        assert_eq!(looks(), [Look::Follow; 2], "also at rest");

        assert_eq!(begins(&modes, process, "acceptEdits"), None);
        assert!(!modes.awaits_wider(CHAT, process));
        assert_eq!(modes.kept(CHAT), None);
    }

    #[test]
    fn a_refused_choice_stays_until_the_person_picks_what_the_process_has() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        hold(&modes).choose("plan", process, None, None, None);
        hold(&modes).refused();
        assert!(begins(&modes, process, "manual").is_some());
        hold(&modes).has("manual", process, true, None);
        assert_eq!(begins(&modes, process, "manual"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
    }

    /// What only the provider's own record names holds nothing up, also where
    /// another daemon took it up. What the person chose does.
    #[test]
    fn a_mode_from_a_record_that_is_not_taken_is_dropped() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let not_taken = || {
            for _ in 0..UNTAKEN {
                assert!(begins(&modes, process, "acceptEdits").is_some());
                asks(&modes, process);
                assert!(begins(&modes, process, "acceptEdits").is_some());
                told_ago(&modes, TOLD_AGAIN);
            }
            told_ago(&modes, UNANSWERED);
        };
        modes.note_recorded(CHAT, "plan");
        // An account move owes it again.
        modes.note(CHAT, Some("plan"));
        not_taken();
        assert_eq!(modes.untaken(CHAT, process), None, "the chat says nothing");
        assert_eq!(begins(&modes, process, "acceptEdits"), None);
        assert_eq!(modes.kept(CHAT), None);

        modes.note_recorded(CHAT, "plan");
        hold(&modes).note_choice(Some("plan".into()));
        modes.note(CHAT, Some("plan"));
        not_taken();
        assert!(modes.untaken(CHAT, process).is_some());
        assert!(begins(&modes, process, "acceptEdits").is_some());
    }

    /// As a wider mode Codex can't name, or Claude not saying which it has.
    #[test]
    fn a_process_that_tells_no_mode_is_not_waited_for_because_of_a_record() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let silent = || sends(&modes, process, None, None, false);
        modes.note_recorded(CHAT, "plan");
        assert!(silent().is_some());
        asks(&modes, process);
        assert!(silent().is_some());
        told_ago(&modes, UNANSWERED);
        assert_eq!(silent(), None);
        assert_eq!(modes.kept(CHAT), None);
    }

    /// A refusal is known at once. A process that is only slow has its time.
    #[test]
    fn a_slow_process_is_waited_for_longer_than_one_that_refuses() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        modes.note_recorded(CHAT, "plan");
        for _ in 0..2 {
            asks(&modes, process);
            assert!(modes.is_unanswered(CHAT, process));
            told_ago(&modes, UNANSWERED / 2);
            assert!(begins(&modes, process, "acceptEdits").is_some());
        }
        assert!(refuses(&modes, process, "manual").is_some(), "another one");
        // It takes the mode after all.
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert!(!modes.is_unanswered(CHAT, process));

        modes.note_recorded(CHAT, "plan");
        asks(&modes, process);
        assert_eq!(refuses(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT), None);

        // What it refused before it was asked shows until it is.
        modes.note(CHAT, Some("bypass"));
        assert!(!modes.is_unanswered(CHAT, process), "not told yet");
        assert!(modes.tells(CHAT, process, true));
        modes.asks_at_rest(CHAT, process, true);
        assert!(refuses(&modes, process, "bypass").is_some());
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert_eq!(refuses(&modes, process, "bypass"), None);
        assert_eq!(modes.let_go(CHAT).as_deref(), Some("bypass"));

        // What the person chose stays, whatever the process answers.
        hold(&modes).choose("plan", process, None, None, None);
        modes.asks_at_rest(CHAT, process, false);
        assert!(refuses(&modes, process, "plan").is_some());
    }

    /// The process lets go of it by itself, and a goal's turn can begin before
    /// anyone looks.
    #[test]
    fn a_mode_from_a_record_let_go_before_a_turn_is_not_told_again() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let lets_go = |turn| {
            let shown = Shown {
                chat: "chat",
                before: modes.before(),
                instance: process,
                mode: Some("acceptEdits"),
                next: None,
                refused: Some("plan"),
                turn,
                joins_turn: false,
                same: &|one, other| one == other,
                within: &within,
                outlasts: &|_| true,
                starts_in_more: &|_| true,
                goes_on_without: &|_| false,
                stays_within: &|_| false,
            };
            modes.shows(CHAT, &shown, true).unwrap()
        };
        for turn in [Some(1), None] {
            modes.note_recorded(CHAT, "plan");
            asks(&modes, process);
            assert!(modes.is_unanswered(CHAT, process));
            assert_eq!(lets_go(turn), (None, true));
            assert_eq!(modes.kept(CHAT), None);
            assert_eq!(
                modes.look(CHAT, process, (1, false), false).0,
                Look::Nothing
            );
        }
        // What the person chose, or the conversation started in, stays.
        modes.note(CHAT, Some("plan"));
        asks(&modes, process);
        assert_eq!(lets_go(Some(1)).0.as_deref(), Some("plan"));
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    /// It is there to allow more, so nothing waits for it. The next process can
    /// have an account that takes it.
    #[test]
    fn a_wider_mode_that_a_process_does_not_take_is_let_go_there() {
        let modes = Arc::new(OwedModes::default());
        for refused in [true, false] {
            let process = Uuid::new_v4();
            modes.note(CHAT, Some("bypass"));
            assert!(begins(&modes, process, "acceptEdits").is_some());
            asks(&modes, process);
            assert!(begins(&modes, process, "acceptEdits").is_some());
            if refused {
                assert_eq!(refuses(&modes, process, "bypass"), None);
            } else {
                told_ago(&modes, UNANSWERED);
                assert_eq!(begins(&modes, process, "acceptEdits"), None);
            }
            assert_eq!(modes.get(CHAT), None);
            assert_eq!(modes.untaken(CHAT, process), None);
            assert_eq!(modes.let_go(CHAT).as_deref(), Some("bypass"));
            // It isn't told again there, nor after another turn.
            for turn in [(1, false), (2, false)] {
                assert_ne!(modes.look(CHAT, process, turn, false).0, Look::Give);
            }
            assert_eq!(begins(&modes, process, "acceptEdits"), None);

            // The next one is.
            modes.opens(CHAT);
            assert_eq!(modes.let_go(CHAT), None);
            assert_eq!(modes.get(CHAT).as_deref(), Some("bypass"));
        }

        // What joins a turn doesn't wait for it either, what follows one does.
        let process = Uuid::new_v4();
        let during = |joins| sends(&modes, process, Some("acceptEdits"), Some(1), joins);
        assert_eq!(during(true), None);
        assert!(during(false).is_some());
        assert_eq!(modes.let_go(CHAT), None, "it may still take it");
        assert!(modes.lets_go(CHAT, process, "acceptEdits", |asked| within(
            "acceptEdits",
            asked
        )));
        assert_eq!(during(false), None);

        // One that may allow more is no reason to go on, so it is told again.
        let unknown = sends(&modes, process, None, None, false);
        assert_eq!(unknown.as_deref(), Some("bypass"));
        assert_eq!(modes.let_go(CHAT), None);
        assert_eq!(modes.look(CHAT, process, (2, false), false).0, Look::Give);
        assert!(modes.lets_go(CHAT, process, "acceptEdits", |asked| within(
            "acceptEdits",
            asked
        )));

        // A narrower one the person chooses there counts instead.
        hold(&modes).choose("plan", process, None, None, None);
        modes.asks_at_rest(CHAT, process, false);
        assert!(refuses(&modes, process, "plan").is_some());
        assert!(!modes.lets_go(CHAT, process, "acceptEdits", |asked| within(
            "acceptEdits",
            asked
        )));
    }

    /// The person can choose one in the process itself before anything looks at
    /// it again.
    #[test]
    fn a_narrower_mode_counts_right_after_a_wider_one_was_let_go() {
        for by_a_look in [true, false] {
            let modes = Arc::new(OwedModes::default());
            let process = Uuid::new_v4();
            modes.note(CHAT, Some("bypass"));
            asks(&modes, process);
            if by_a_look {
                assert_eq!(refuses(&modes, process, "bypass"), None);
            } else {
                assert!(modes.lets_go(CHAT, process, "acceptEdits", |asked| within(
                    "acceptEdits",
                    asked
                )));
            }
            assert_eq!(modes.let_go(CHAT).as_deref(), Some("bypass"));
            assert_eq!(begins(&modes, process, "plan"), None);
            assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"), "{by_a_look}");
        }
    }

    /// A provider can take no mode during a turn, and then takes the same one.
    #[test]
    fn what_a_process_answers_during_a_turn_says_nothing_of_after_it() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let during = || sends(&modes, process, Some("acceptEdits"), Some(1), false);
        modes.note_recorded(CHAT, "plan");
        // Told as a turn began, and during it.
        asks(&modes, process);
        told_ago(&modes, UNANSWERED);
        assert!(during().is_some());
        assert!(modes.tells(CHAT, process, true));
        modes.asks_in_turn(CHAT, process);
        assert!(during().is_some());
        told_ago(&modes, UNANSWERED);
        assert!(refuses(&modes, process, "plan").is_some(), "it just ended");

        let (look, _) = modes.look(CHAT, process, (1, true), false);
        assert_eq!(look, Look::Follow);
        let (look, _) = modes.look(CHAT, process, (1, false), false);
        assert_eq!(look, Look::Give, "at once after the turn");
        asks(&modes, process);
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    #[test]
    fn only_who_held_the_mode_of_a_conversation_may_have_changed_it() {
        let modes = Arc::new(OwedModes::default());
        let before = modes.releases();
        drop(modes.hold("another", Duration::ZERO));
        assert!(!modes.may_have_been_held(CHAT, before));
        let held = hold(&modes);
        assert!(modes.may_have_been_held(CHAT, before));
        drop(held);
        assert!(modes.may_have_been_held(CHAT, before));
        assert!(!modes.may_have_been_held(CHAT, modes.releases()));
    }

    /// Notes `mode`, which a look that began at `before` read in a process at
    /// rest.
    fn reads(
        modes: &OwedModes,
        instance: Uuid,
        before: Before,
        mode: &str,
    ) -> Option<(Option<String>, bool)> {
        let shown = Shown {
            chat: "chat",
            before,
            instance,
            mode: Some(mode),
            next: None,
            refused: None,
            turn: None,
            joins_turn: false,
            same: &|one, other| one == other,
            within: &within,
            outlasts: &|_| true,
            starts_in_more: &|_| true,
            goes_on_without: &|_| false,
            stays_within: &|_| false,
        };
        modes.shows(CHAT, &shown, true)
    }

    #[test]
    fn a_look_notes_nothing_older_than_what_who_held_the_mode_noted() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        hold(&modes).has("manual", process, true, None);
        let before = modes.before();
        hold(&modes).has("plan", process, true, None);
        assert_eq!(reads(&modes, process, before, "manual"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        let again = reads(&modes, process, modes.before(), "plan");
        assert_eq!(again, Some((None, false)));
    }

    #[test]
    fn a_look_notes_nothing_older_than_what_another_look_noted() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        hold(&modes).has("manual", process, true, None);
        let before = modes.before();
        let reads = |before, mode| reads(&modes, process, before, mode);
        assert_eq!(reads(before, "plan"), Some((None, true)));
        assert_eq!(reads(before, "manual"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));

        // One that changed nothing is no reason to read again.
        let before = modes.before();
        assert_eq!(reads(before, "plan"), Some((None, false)));
        assert_eq!(reads(before, "plan"), Some((None, false)));
    }

    /// Whoever chose a mode before the provider named the conversation holds it
    /// by the chat's ID.
    #[test]
    fn a_look_notes_nothing_while_the_mode_is_held_by_the_chats_id() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        hold(&modes).has("bypass", process, true, None);
        let held = modes.hold("chat", Duration::ZERO);
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("bypass"));
        drop(held);
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    #[test]
    fn a_mode_changed_outside_cagents_leaves_only_an_offer() {
        let modes = Arc::new(OwedModes::default());
        let instance = Uuid::new_v4();
        modes.note(CHAT, Some("acceptEdits"));
        assert_eq!(modes.known(CHAT), 0);
        modes.knows(CHAT, 7);
        modes.knows(CHAT, 5);
        assert_eq!(modes.known(CHAT), 7);
        let offer = Offer {
            instead: Some("plan".into()),
            mode: "acceptEdits".into(),
        };
        hold(&modes).offer(offer.clone());
        assert_eq!(modes.offered(CHAT), Some(offer));
        // The process that opens in it has it, and nothing asks for another.
        assert_eq!(sends(&modes, instance, Some("plan"), None, false), None);
        let (look, _) = modes.look(CHAT, instance, (0, false), false);
        assert_ne!(look, Look::Give);

        let held = modes.hold(CHAT, Duration::ZERO).unwrap();
        held.note_choice(Some("acceptEdits".into()));
        assert_eq!(modes.offered(CHAT), None);
        assert!(modes.known(CHAT) > 7, "the choice is known");
    }

    /// The narrower one its record names isn't taken. Nothing goes on in more
    /// than the one that was kept, nor is anything widened to that.
    #[test]
    fn a_narrower_mode_that_is_not_taken_leaves_the_one_kept_as_the_most() {
        let modes = Arc::new(OwedModes::default());
        for (kept, still) in [("manual", Some("manual")), ("bypass", None)] {
            for refused in [true, false] {
                let instance = Uuid::new_v4();
                let offer = Offer {
                    instead: Some("plan".into()),
                    mode: kept.into(),
                };
                hold(&modes).offer(offer);
                assert!(!modes.is_recorded(CHAT) && !modes.waits_no_longer(CHAT));
                assert!(begins(&modes, instance, "acceptEdits").is_some());
                asks(&modes, instance);
                let owed = if refused {
                    refuses(&modes, instance, "plan")
                } else {
                    told_ago(&modes, UNANSWERED);
                    begins(&modes, instance, "acceptEdits")
                };
                assert_eq!(owed.as_deref(), still, "{refused}");
                assert_eq!(begins(&modes, instance, "acceptEdits").as_deref(), still);
                assert_eq!(modes.kept(CHAT).as_deref(), Some(kept));
                assert_eq!(modes.offered(CHAT), None);
            }
        }

        // One that the process had stays.
        let instance = Uuid::new_v4();
        let offer = Offer {
            instead: Some("plan".into()),
            mode: "manual".into(),
        };
        hold(&modes).offer(offer);
        assert_eq!(begins(&modes, instance, "plan"), None);
        assert!(!modes.falls_back(CHAT));
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    /// No mode stands for what its record names.
    #[test]
    fn the_most_a_chat_is_to_have_is_asked_for_only_where_its_process_has_more() {
        let modes = Arc::new(OwedModes::default());
        let offer = || Offer {
            instead: None,
            mode: "manual".into(),
        };
        let instance = Uuid::new_v4();
        hold(&modes).offer(offer());
        assert_eq!(begins(&modes, instance, "plan"), None);
        assert_eq!(modes.get(CHAT), None, "it has no more");
        assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
        assert!(modes.is_most(CHAT), "nor may the next one have more");

        for opened in [Some("bypass"), None] {
            let instance = Uuid::new_v4();
            hold(&modes).offer(offer());
            let owed = sends(&modes, instance, opened, None, false);
            assert_eq!(owed.as_deref(), Some("manual"));
            asks(&modes, instance);
            told_ago(&modes, UNANSWERED);
            let owed = sends(&modes, instance, opened, None, false);
            assert_eq!(owed.as_deref(), Some("manual"), "nothing goes on in more");
            assert_eq!(begins(&modes, instance, "manual"), None);
            assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
            assert!(!modes.is_most(CHAT), "it was given that");
        }
    }

    /// What the person chooses counts instead of the most the chat is to have,
    /// though the process has no more than that either way.
    #[test]
    fn a_wider_choice_takes_the_place_of_the_most_a_chat_is_to_have() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let offer = Offer {
            instead: None,
            mode: "bypass".into(),
        };
        hold(&modes).offer(offer);
        assert_eq!(begins(&modes, process, "plan"), None);
        hold(&modes).choose_wider("manual", process);
        assert_eq!(begins(&modes, process, "plan"), None);
        assert!(modes.is_most(CHAT), "its process doesn't have it yet");
        assert_eq!(begins(&modes, process, "manual"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
        assert!(!modes.is_most(CHAT));
    }

    /// A process can have less than what is kept, which the person then
    /// chooses there.
    #[test]
    fn a_wider_choice_counts_as_one_where_that_mode_is_kept_already() {
        let modes = Arc::new(OwedModes::default());
        let most = || {
            let offer = Offer {
                instead: None,
                mode: "manual".into(),
            };
            hold(&modes).offer(offer);
        };
        let recorded = || modes.note_recorded(CHAT, "manual");
        for (keep, opened) in [(&most as &dyn Fn(), "plan"), (&recorded, "manual")] {
            let process = Uuid::new_v4();
            keep();
            assert_eq!(begins(&modes, process, opened), None);
            assert!(modes.is_most(CHAT) || modes.is_recorded(CHAT));
            hold(&modes).choose_wider("manual", process);
            assert_eq!(begins(&modes, process, "manual"), None);
            assert!(!modes.is_most(CHAT) && !modes.is_recorded(CHAT));
            assert!(!modes.awaits_wider(CHAT, process));
            assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
        }
    }

    #[test]
    fn a_fork_is_owed_the_mode_of_the_chat_it_was_made_from() {
        let modes = Arc::new(OwedModes::default());
        let mut fork = ForkMade {
            id: CHAT.into(),
            permission_mode: Some("plan".into()),
            confirmed: false,
            left_to_do: "a goal".into(),
        };
        let made = crate::host::agent_execution::now();
        assert!(modes.forked(&fork));
        assert_eq!(modes.get(CHAT).as_deref(), Some("plan"));
        let known = modes.known(CHAT);
        let told = crate::host::agent_execution::now();
        assert!(
            (made..=told).contains(&known),
            "what is chosen for it from now on counts"
        );
        assert_eq!(modes.to_do(CHAT).as_deref(), Some("a goal"));
        assert!(!modes.is_recorded(CHAT));

        // Told again once the person has the fork, it changes nothing.
        hold(&modes).choose("acceptEdits", Uuid::new_v4(), None, None, None);
        assert!(!modes.forked(&fork));
        assert_eq!(modes.kept(CHAT).as_deref(), Some("acceptEdits"));

        // What it has to finish counts also where it has the mode.
        fork.confirmed = true;
        assert!(modes.forked(&fork));
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert_eq!(modes.to_do(CHAT).as_deref(), Some("a goal"));

        // The chat has permissions that no mode stands for.
        fork.permission_mode = None;
        assert!(modes.forked(&fork));
        assert_eq!(modes.kept(CHAT), None);
        assert!(!modes.forks_with_less(CHAT));
        fork.confirmed = false;
        assert!(modes.forked(&fork));
        assert_eq!(modes.kept(CHAT).as_deref(), Some("readOnly"));
        assert!(modes.forks_with_less(CHAT) && modes.any());
        hold(&modes).note_choice(Some("plan".into()));
        assert!(!modes.forks_with_less(CHAT));
    }

    #[test]
    fn what_a_process_leaves_to_do_waits_for_the_next_one() {
        let modes = OwedModes::default();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let goal = r#"{"goal":{"createdAt":7,"objective":"Fix the build"},"profile":null}"#;
        assert_eq!(modes.to_do(CHAT), None);
        assert!(!modes.leaves_to_do(CHAT, first, true, ""));
        assert!(modes.leaves_to_do(CHAT, first, true, goal));
        assert!(!modes.leaves_to_do(CHAT, first, false, goal), "it ended");
        assert_eq!(modes.to_do(CHAT).as_deref(), Some(goal));

        // Once the next one did it, the one before no longer counts.
        assert!(modes.leaves_to_do(CHAT, second, true, ""));
        assert!(!modes.leaves_to_do(CHAT, first, false, goal));
        assert_eq!(modes.to_do(CHAT), None);

        // A terminal can change the goal unseen, but not what is denied.
        assert!(modes.leaves_to_do(CHAT, second, true, goal));
        assert!(modes.forget_goal(CHAT));
        assert_eq!(modes.to_do(CHAT), None);
        let both =
            r#"{"goal":{"createdAt":7,"objective":"Fix the build"},"profile":{"id":"mine"}}"#;
        assert!(modes.leaves_to_do(CHAT, second, true, both));
        assert!(modes.forget_goal(CHAT));
        assert!(!modes.forget_goal(CHAT));
        assert_eq!(
            modes.to_do(CHAT).as_deref(),
            Some(r#"{"goal":null,"profile":{"id":"mine"}}"#)
        );
        // Whoever has it in a terminal can archive it there.
        let fork = r#"{"goal":null,"profile":null,"unarchive":true}"#;
        assert!(modes.leaves_to_do(CHAT, second, true, fork));
        assert!(modes.forget_goal(CHAT));
        assert_eq!(modes.to_do(CHAT), None);
    }

    /// Only what nobody chose gives way to a message.
    #[test]
    fn a_message_waits_only_so_long_for_a_mode_from_a_record() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        assert!(!modes.waits_no_longer(CHAT));
        modes.note(CHAT, Some("plan"));
        assert!(!modes.waits_no_longer(CHAT));
        modes.note_recorded(CHAT, "plan");
        let held = hold(&modes);
        held.leaves(Uuid::new_v4());
        assert!(!modes.waits_no_longer(CHAT), "it changes accounts");
        drop(held);
        assert!(modes.waits_no_longer(CHAT));
        assert_eq!(modes.kept(CHAT), None);

        modes.note_recorded(CHAT, "plan");
        assert_eq!(begins(&modes, process, "plan"), None);
        assert!(!modes.waits_no_longer(CHAT), "nothing waits");
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    /// Whichever comes first, the choice or the time that the record's mode
    /// has.
    #[test]
    fn a_wider_choice_counts_before_a_record_is_given_up() {
        let modes = Arc::new(OwedModes::default());
        for told_first in [true, false] {
            let process = Uuid::new_v4();
            modes.note_recorded(CHAT, "plan");
            assert!(begins(&modes, process, "bypass").is_some());
            asks(&modes, process);
            if told_first {
                told_ago(&modes, UNANSWERED);
            }
            hold(&modes).choose_wider("manual", process);
            told_ago(&modes, UNANSWERED);
            assert!(begins(&modes, process, "bypass").is_some());
            assert_eq!(begins(&modes, process, "manual"), None);
            assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
            assert!(!modes.is_recorded(CHAT));
        }
    }

    /// It counts as chosen, also for the next daemon. Only on another account
    /// is it given again, and then a process has to take it.
    #[test]
    fn the_mode_a_conversation_started_in_counts_until_another_is_chosen() {
        let home = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&home.path().join("registry.sqlite3")).unwrap();
        let modes = Arc::new(OwedModes::default());
        let chose = |mode: &str| modes.chose(CHAT, |chosen| chosen == mode);
        let mut start_again = || {
            modes.save(&mut registry).unwrap();
            modes.start_again(&registry);
        };
        let held = hold(&modes);
        assert!(!modes.starts(CHAT, "bypass"), "another may be chosen now");
        drop(held);
        assert!(modes.starts(CHAT, "bypass"));
        start_again();
        assert!(chose("bypass"));
        assert_eq!(modes.started_elsewhere(CHAT), None);
        modes.moves(CHAT, None);
        start_again();
        assert!(modes.starts(CHAT, "manual"));
        assert_eq!(modes.started_elsewhere(CHAT).as_deref(), Some("bypass"));
        modes.note(CHAT, Some("bypass"));
        assert!(!modes.is_recorded(CHAT));
        assert!(!modes.waits_no_longer(CHAT));
        modes.note(CHAT, None);

        // The same one again changes nothing, and one that is undone neither.
        let held = hold(&modes);
        let before = held.overrules("bypass");
        held.confirms("bypass".into());
        assert_eq!(modes.started_elsewhere(CHAT).as_deref(), Some("bypass"));
        held.overrules("plan");
        assert!(!chose("bypass"));
        held.confirms_again(before);
        assert!(chose("bypass"));
        held.note_choice(Some("plan".into()));
        held.overrules("plan");
        drop(held);
        assert!(modes.starts(CHAT, "bypass"));
        start_again();
        assert!(!chose("bypass"));
    }

    /// The last daemon can have ended before it heard of that. What it saved is
    /// still given to a process that has more, that refused it, that was told it
    /// here or that this daemon opens, and so is one that no process had yet.
    #[test]
    fn a_saved_mode_gives_way_to_a_narrower_one_the_process_has() {
        let home = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&home.path().join("registry.sqlite3")).unwrap();
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let mut saved = |mode: &str| {
            modes.note(CHAT, Some(mode));
            modes.save(&mut registry).unwrap();
            modes.start_again(&registry);
        };
        saved("manual");
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.get(CHAT), None, "it goes on in that");
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert_eq!(begins(&modes, process, "manual"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));

        let stays = |mode: &str, owed: Option<String>| {
            assert_eq!(owed.as_deref(), Some(mode));
            assert_eq!(modes.kept(CHAT).as_deref(), Some(mode));
        };
        saved("manual");
        stays("manual", begins(&modes, process, "acceptEdits"));
        saved("manual");
        stays("manual", refuses_in(&modes, process, "plan", "manual"));
        saved("manual");
        asks(&modes, process);
        stays("manual", begins(&modes, process, "plan"));
        saved("manual");
        modes.opens(CHAT);
        stays("manual", begins(&modes, process, "plan"));
        saved("bypass");
        stays("bypass", begins(&modes, process, "plan"));
    }

    /// Each look at the open chats asks whether there is something to save.
    #[test]
    fn only_what_was_noted_since_is_compared_with_what_is_saved() {
        let home = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&home.path().join("registry.sqlite3")).unwrap();
        let modes = Arc::new(OwedModes::default());
        let unsaved = || modes.state().has_unsaved();
        assert!(!unsaved());

        // Every kind of row is saved, changed and taken away again.
        for conversation in [CHAT, "another"] {
            modes.note(conversation, Some("plan"));
            modes.knows(conversation, 7);
        }
        modes.note_recorded("recorded", "plan");
        assert!(modes.starts("started", "plan"));
        assert!(modes.leaves_to_do("left", Uuid::new_v4(), true, "a goal"));
        assert!(unsaved());
        modes.save(&mut registry).unwrap();
        assert!(!unsaved());
        let saved = registry.owed_modes().unwrap();
        let rows = [
            (CHAT.to_owned(), "plan"),
            ("another".into(), "plan"),
            (format!("{KNOWN}{CHAT}"), "7"),
            (format!("{KNOWN}another"), "7"),
            (format!("{RECORDED}recorded"), "plan"),
            ("started:started".into(), "plan"),
            (format!("{TO_DO}left"), "a goal"),
        ];
        assert_eq!(saved, rows.map(|(row, mode)| (row, mode.to_owned())).into());

        // What is known of the process alone isn't saved.
        let process = Uuid::new_v4();
        asks(&modes, process);
        assert!(!unsaved());

        modes.moves("started", None);
        assert!(unsaved(), "the same mode is saved as another kind of row");
        modes.note("recorded", Some("manual"));
        modes.note(CHAT, None);
        assert!(modes.leaves_to_do("left", process, true, ""));
        modes.save(&mut registry).unwrap();
        let rows = [
            ("another".to_owned(), "plan"),
            (format!("{KNOWN}another"), "7"),
            ("recorded".into(), "manual"),
            ("moved:started".into(), "plan"),
        ];
        let rows: Modes = rows.map(|(row, mode)| (row, mode.to_owned())).into();
        assert_eq!(registry.owed_modes().unwrap(), rows);

        // The next daemon has nothing to save either, until something changes.
        modes.start_again(&registry);
        modes.save(&mut registry).unwrap();
        assert!(!unsaved());
        assert_eq!(registry.owed_modes().unwrap(), rows);
        modes.note("another", Some("manual"));
        assert!(unsaved());
        modes.note("another", Some("plan"));
        assert!(!unsaved());
    }

    /// Also where most of what is kept is of conversations an earlier daemon had.
    #[test]
    fn a_process_that_begins_another_conversation_takes_its_mode_along() {
        let home = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&home.path().join("registry.sqlite3")).unwrap();
        let modes = Arc::new(OwedModes::default());
        modes.note(CHAT, Some("plan"));
        modes.note("another", Some("manual"));
        modes.save(&mut registry).unwrap();
        modes.start_again(&registry);

        let process = Uuid::new_v4();
        modes.look(CHAT, process, (1, false), false);
        modes.named("cleared", "chat", Uuid::new_v4());
        assert_eq!(modes.kept("cleared"), None);
        modes.named("cleared", "chat", process);
        assert_eq!(modes.kept("cleared").as_deref(), Some("plan"));
        assert!(modes.is_in("cleared", process));
        assert!(!modes.is_in(CHAT, process));
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    /// Also for the next daemon, which doesn't know that they chose it.
    #[test]
    fn choosing_the_mode_a_conversation_started_in_holds_it_to_that() {
        let home = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&home.path().join("registry.sqlite3")).unwrap();
        let modes = Arc::new(OwedModes::default());
        assert!(modes.starts(CHAT, "plan"));
        let held = hold(&modes);
        held.note_choice(Some("plan".into()));
        held.overrules("plan");
        held.confirms("plan".into());
        drop(held);
        modes.save(&mut registry).unwrap();
        modes.start_again(&registry);
        modes.moves(CHAT, None);
        modes.note(CHAT, Some("plan"));
        modes.save(&mut registry).unwrap();
        modes.start_again(&registry);
        assert!(!modes.is_recorded(CHAT));

        let process = Uuid::new_v4();
        asks(&modes, process);
        told_ago(&modes, UNANSWERED);
        assert!(refuses(&modes, process, "plan").is_some());
        assert!(!modes.waits_no_longer(CHAT));
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    /// The daemon still reads what was saved when the person chooses.
    #[test]
    fn a_choice_made_while_the_daemon_starts_is_newer_than_what_was_saved() {
        let home = tempfile::tempdir().unwrap();
        let mut registry = Registry::at(&home.path().join("registry.sqlite3")).unwrap();
        let before = Arc::new(OwedModes::default());
        hold(&before).confirms("bypass".into());
        before.save(&mut registry).unwrap();

        let modes = Arc::new(OwedModes::default());
        let held = hold(&modes);
        held.note_choice(Some("plan".into()));
        held.overrules("plan");
        drop(held);
        modes.load(&registry).unwrap();
        assert!(!modes.chose(CHAT, |mode| mode == "bypass"));
        assert!(modes.chose(CHAT, |mode| mode == "plan"));
    }

    #[test]
    fn a_mode_from_a_record_that_is_taken_stays_kept() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        modes.note_recorded(CHAT, "plan");
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert!(modes.state().owed[CHAT].recorded);
        // What the process changes to is no longer the record's.
        assert_eq!(begins(&modes, process, "manual"), None);
        assert!(!modes.state().owed[CHAT].recorded);
    }

    /// As in a terminal of the same conversation.
    #[test]
    fn a_newer_narrower_mode_of_the_process_replaces_what_was_owed() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        modes.note(CHAT, Some("manual"));
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert!(modes.tells(CHAT, process, true));
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        // A wider one so soon can still come from what the process was told.
        modes.note(CHAT, Some("plan"));
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert!(modes.tells(CHAT, process, true));
        assert!(begins(&modes, process, "manual").is_some());
    }

    /// Claude can leave the one it opened in by itself.
    #[test]
    fn a_wider_mode_shown_while_a_narrower_one_is_not_taken_does_not_count() {
        for told_first in [true, false] {
            let modes = Arc::new(OwedModes::default());
            let process = Uuid::new_v4();
            modes.note(CHAT, Some("plan"));
            // Given it as it opened, which failed.
            modes.opened_in(CHAT, process, "bypass");
            if told_first {
                asks(&modes, process);
            }
            assert!(begins(&modes, process, "manual").is_some());
            // Asked again, it doesn't take it either.
            told_ago(&modes, TOLD_AGAIN);
            asks(&modes, process);
            told_long_ago(&modes);
            assert!(begins(&modes, process, "manual").is_some(), "{told_first}");
            assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
            // What it changes to from there on is a choice.
            assert_eq!(begins(&modes, process, "acceptEdits"), None);
        }
    }

    #[test]
    fn a_narrower_mode_counts_at_once_where_the_one_owed_was_not_taken() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        modes.note(CHAT, Some("manual"));
        modes.opened_in(CHAT, process, "bypass");
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    /// The process can take the mode and go on to a narrower one before anything
    /// looks, as where its agent begins to plan.
    #[test]
    fn a_narrower_mode_counts_where_nothing_looked_since_the_choice() {
        let chosen = |late| {
            let modes = Arc::new(OwedModes::default());
            let process = Uuid::new_v4();
            hold(&modes).choose("acceptEdits", process, None, late, Some("bypass"));
            (modes, process)
        };
        let (modes, process) = chosen(None);
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));

        // It has yet to take the mode.
        let (modes, process) = chosen(None);
        assert!(begins(&modes, process, "bypass").is_some());
        assert_eq!(modes.kept(CHAT).as_deref(), Some("acceptEdits"));

        // An earlier choice arrives only now.
        let (modes, process) = chosen(Some("plan"));
        assert!(begins(&modes, process, "plan").is_some());
        assert_eq!(modes.kept(CHAT).as_deref(), Some("acceptEdits"));

        // It went to a wider one by itself, however late that is seen.
        let modes = Arc::new(OwedModes::default());
        hold(&modes).choose("plan", process, None, None, Some("bypass"));
        told_long_ago(&modes);
        assert!(begins(&modes, process, "manual").is_some());
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    /// Nothing asks for the one it was let go of again, so nothing but a choice
    /// has the process change to another.
    #[test]
    fn a_wider_mode_counts_where_the_chat_goes_on_without_the_one_owed() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        modes.note(CHAT, Some("acceptEdits"));
        modes.opened_in(CHAT, process, "manual");
        assert!(modes.lets_go(CHAT, process, "manual", |asked| within("manual", asked)));
        assert_eq!(begins(&modes, process, "manual"), None);
        assert_eq!(begins(&modes, process, "bypass"), None);
        assert_eq!(modes.kept(CHAT), None, "the next process starts in less");
    }

    /// As Codex on the way to it, or where it took only a part.
    #[test]
    fn a_process_that_tells_no_mode_never_settles_what_is_owed() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        hold(&modes).choose("plan", process, None, None, None);
        assert!(begins(&modes, process, "bypass").is_some());
        told_long_ago(&modes);
        let still = sends(&modes, process, None, None, false);
        assert_eq!(still.as_deref(), Some("plan"));
        assert_eq!(modes.get(CHAT).as_deref(), Some("plan"));
        assert_eq!(begins(&modes, process, "plan"), None);
    }

    #[test]
    fn a_choice_made_before_the_conversation_has_a_name_goes_with_it() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let unnamed = modes.hold("chat", Duration::ZERO).unwrap();
        unnamed.choose("plan", process, None, None, None);
        drop(unnamed);
        modes.named(CHAT, "chat", process);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert_eq!(modes.kept("chat"), None);
        // One that is cleared goes on under another name.
        modes.named("cleared", "chat", process);
        assert_eq!(modes.kept("cleared").as_deref(), Some("plan"));
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
    }

    #[test]
    fn a_process_at_rest_is_looked_at_again_only_where_a_terminal_shares_it() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let look = |turn, shared| modes.look(CHAT, process, turn, shared).0;
        assert_eq!(look((1, false), false), Look::Nothing);
        modes.note(CHAT, Some("plan"));
        assert_eq!(look((1, false), false), Look::Give);
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(look((1, false), false), Look::Follow);
        assert_eq!(look((1, false), false), Look::Nothing);
        assert_eq!(look((1, false), true), Look::Follow);
        assert_eq!(look((2, true), false), Look::Follow);
    }

    /// Mail and runs wait for the mode, and nothing else would give it.
    #[test]
    fn a_process_that_does_not_take_its_mode_is_told_again_and_again() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        let look = |turn| modes.look(CHAT, process, turn, false);
        hold(&modes).choose("plan", process, Some(1), None, None);
        assert_eq!(look((1, true)), (Look::Follow, None), "its end is told");
        assert_eq!(modes.untaken(CHAT, process), None);
        // The turn's end can have changed what it answers.
        for next in [2, 4, 8] {
            let (look, again) = look((1, false));
            assert_eq!(look, Look::Give);
            assert_eq!(again, Some(Duration::from_secs(next)));
            assert!(modes.tells(CHAT, process, false));
            assert!(!modes.tells(CHAT, process, false), "not at once");
            let (look, again) = modes.look(CHAT, process, (1, false), false);
            assert_eq!(look, Look::Follow);
            assert!(again.unwrap() <= Duration::from_secs(next));
            let mut state = modes.state();
            let told = state.owed.get_mut(CHAT).unwrap().process.as_mut().unwrap();
            told.tried = Instant::now().checked_sub(Duration::from_secs(next));
        }
        assert_eq!(modes.untaken(CHAT, process).as_deref(), Some("plan"));
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert_eq!(begins(&modes, process, "plan"), None);
        assert_eq!(modes.untaken(CHAT, process), None);
        assert!(again_after(u32::MAX) <= TOLD_RARELY);
    }

    #[test]
    fn a_wider_choice_that_never_shows_gives_way_to_the_narrower_one() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        modes.note(CHAT, Some("plan"));
        hold(&modes).choose_wider("manual", process);
        let (look, again) = modes.look(CHAT, process, (1, false), false);
        assert_eq!(look, Look::Follow);
        assert!(again.is_some_and(|again| again <= WIDER_ARRIVES));
        assert!(!modes.tells(CHAT, process, true));
        {
            let mut state = modes.state();
            let told = state.owed.get_mut(CHAT).unwrap().process.as_mut().unwrap();
            told.wider_since = Instant::now().checked_sub(WIDER_ARRIVES);
        }
        let (look, _) = modes.look(CHAT, process, (1, false), false);
        assert_eq!(look, Look::Give);
        assert!(modes.tells(CHAT, process, false));
        // It counts all the same if it comes after all.
        assert_eq!(begins(&modes, process, "manual"), None);
    }

    /// What the provider was asked for before the last choice can come after
    /// that, and says nothing newer.
    #[test]
    fn an_earlier_wider_choice_that_comes_late_does_not_count() {
        let modes = Arc::new(OwedModes::default());
        let process = Uuid::new_v4();
        // Refused, with the wider one still on its way.
        hold(&modes).choose("plan", process, None, Some("bypass"), None);
        hold(&modes).refused();
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert!(begins(&modes, process, "bypass").is_some());
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));

        // The process still had the last choice when that was made.
        modes.note(CHAT, None);
        hold(&modes).has("manual", process, true, None);
        hold(&modes).choose_wider("bypass", process);
        hold(&modes).has("manual", process, true, None);
        assert_eq!(begins(&modes, process, "manual"), None);
        assert_eq!(begins(&modes, process, "bypass").as_deref(), Some("manual"));
        assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
        assert_eq!(begins(&modes, process, "manual"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));
    }

    /// However long the process has had the mode that is kept, it can take up
    /// one choice after the other. What it shows once the last one had its time
    /// is new.
    #[test]
    fn a_wider_choice_does_not_count_while_a_later_one_is_on_its_way() {
        let modes = Arc::new(OwedModes::default());
        let choose_both = || {
            let process = Uuid::new_v4();
            modes.note(CHAT, Some("plan"));
            assert_eq!(begins(&modes, process, "plan"), None);
            hold(&modes).choose_wider("acceptEdits", process);
            hold(&modes).choose_wider("manual", process);
            process
        };
        let process = choose_both();
        assert!(begins(&modes, process, "acceptEdits").is_some());
        assert_eq!(modes.kept(CHAT).as_deref(), Some("plan"));
        assert_eq!(begins(&modes, process, "manual"), None);
        assert_eq!(modes.kept(CHAT).as_deref(), Some("manual"));

        let process = choose_both();
        {
            let mut state = modes.state();
            let chosen = state.owed.get_mut(CHAT).unwrap().process.as_mut().unwrap();
            chosen.wider_since = Instant::now().checked_sub(WIDER_ARRIVES);
        }
        assert_eq!(begins(&modes, process, "acceptEdits"), None);
        assert_eq!(modes.kept(CHAT), None, "it is launched in that");
    }
}
