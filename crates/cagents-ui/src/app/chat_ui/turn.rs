//! Grouping a flat transcript into the stretches of work a reader perceives.
//!
//! A provider hands us an ordered list of items and no notion of a turn. The
//! consequence on screen was that one assistant response arrived as three
//! sibling rows, each captioned with the provider's name, with nothing to say
//! they belonged together or which of them was the answer. Grouping is purely
//! a presentation concern - it needs no provider support, only the order the
//! items already arrive in - so it lives here rather than on the wire.
//!
//! A group is one stretch of work, not a whole exchange. Grouping only on the
//! reader's messages meant an hour-long session with a single prompt collapsed
//! into one strip captioned "217 steps": everything the agent said in between
//! was inside a group whose header the reader had to open to find out what had
//! happened since. A group therefore ends wherever the agent hands control
//! back - it says something to the reader, or asks them something - and the
//! work that follows belongs to the next group.

use super::coordination::{Coordinated, MessageRun};
use super::disclosure::Status;
use super::tool_title::Title;
use crate::chat::command_reading::{self, Kind, Reading};
use crate::chat::step_title::{self, Tally};
use crate::chat::{self, Item, ItemContent, Phase, Role, ToolStatus};
use std::{
    borrow::{Borrow, Cow},
    collections::{HashMap, HashSet},
};

/// Where an item belongs inside its group.
///
/// The four roles read very differently and must not share a treatment:
/// `Step` is what the agent did, `Thinking` is it reasoning about what to do,
/// `Commentary` is it narrating while it worked, and `Prose` is what the user
/// asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Slot {
    /// A command, tool call, file change, or search.
    Step,
    /// Reasoning streams inline and collapses behind a disclosure when done.
    Thinking,
    /// Progress narration, and the session notices the harness sends
    /// alongside it. Measured over this workstation's Codex history narration
    /// outnumbers answers roughly seven to one, so it has to recede.
    Commentary,
    /// The answer, or a user message.
    Prose,
    /// A message to another agent, or agents started on a prompt: a step,
    /// drawn as a card among the prose for the words it carries.
    Card,
}

/// One transcript item placed within a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Placed {
    /// Index into the snapshot's item list. An index rather than an owned id
    /// because the previous view cloned every item's id three to seven times
    /// per frame purely to address it.
    pub(super) index: usize,
    pub(super) slot: Slot,
}

/// One stretch of work: what prompted it, what the agent did, and what it said
/// about it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Turn {
    /// The user message that opened the group, in the order its parts
    /// arrived. Empty for work the agent started on its own - a resumed
    /// session's history, a provider greeting, or anything it did after it
    /// last spoke. More than one entry because a single message is not a
    /// single item: a prompt with two attachments reaches the transcript as
    /// three `Role::User` items.
    pub(super) prompt: Vec<usize>,
    pub(super) steps: Vec<Placed>,
    pub(super) prose: Vec<Placed>,
    /// Stretches of reasoning with nothing to read that took long enough to
    /// account for, where they fell among the steps. An open strip lists
    /// them so its total does not hide that much of it was thinking.
    pub(super) pauses: Vec<Pause>,
    /// Set while any step in this group is still running, which is what marks
    /// the live group without needing a separate global flag.
    pub(super) running: bool,
    /// Set while the agent, at work on nothing else, thinks with nothing to
    /// show after this group's steps: the group is running on that thought.
    pub(super) thinking: bool,
    /// Whether this group holds the newest step still running anywhere in the
    /// transcript. Older running groups, such as one waiting on a background
    /// command, leave the activity indicator to newer work.
    pub(super) newest_running: bool,
    /// Whether this is the work the agent is doing now: the newest group,
    /// with nothing said after its steps, while the agent works. Unlike
    /// [`Self::running`] it holds through the moments between one step
    /// finishing and the next starting, so what shows the live work does
    /// not flicker shut between steps, and it does not hold for an older
    /// group still waiting on a background command.
    pub(super) live: bool,
    /// Whether the agent had spoken last when something other than the
    /// reader set it to work again, such as a background command ending or a
    /// helper's report: what it said here ended a turn.
    pub(super) handed_back: bool,
    /// When that set it to work again, which ends the wait after this group.
    resumed_at: Option<u64>,
    /// Whether this group goes on with the work of the one before it, with
    /// nothing said between them: a command ran after that group's edits,
    /// so it stands beneath their cards.
    continues: bool,
    /// Whether the agent is still writing a command after this group's edits.
    /// It has no row until it is whole and says whether that belongs with
    /// them or beneath their cards.
    pub(super) writing: bool,
    /// A failure anywhere in the group, or its last resolved state otherwise.
    /// Collapsing the group must not hide a failed step behind later success.
    pub(super) outcome: Option<ToolStatus>,
    /// How many of the group's steps failed, and how many were refused. A
    /// collapsed strip counts them, so one failure among several steps does
    /// not read as if every step had failed, nor a refusal before later
    /// success go unsaid.
    failed: usize,
    denied: usize,
    /// When this stretch of work began, by its earliest first observation,
    /// and its latest observation. An earlier item can finish after later
    /// items appeared; for a running group this is the last sign of life.
    span: Span,
    /// The span before its latest message card, which the group returns to
    /// when that message leaves it for the messages after it.
    before_card: Span,
    /// What the group took in since that card, such as hidden thinking,
    /// which leaves with the message for the run it starts.
    since_card: Span,
    /// The span before the thoughts drawn after its prose, which leave for
    /// the work they lead to when that work opens a group of its own.
    before_thoughts: Span,
    /// The key the reader's disclosure choice is stored under, and the
    /// collapsed strip's own line. Both are formed here, once per snapshot,
    /// because the view draws them on every frame and they change only when
    /// the transcript does.
    ///
    /// The key is the id of the item that started the group, taken when the
    /// group is created and never revised. A group has no identity of its own -
    /// it is derived from item order on every snapshot - and the reader's
    /// choice to open its steps survives ordinary appended items and status
    /// updates. A tool after narration opens its own group, keyed by that tool,
    /// so adding more prose never moves an existing tool strip's identity.
    pub(super) key: String,
    pub(super) summary: String,
    /// Whether the group's steps are messages to other agents and nothing
    /// else: several sent one after another, which fold into one row as
    /// other steps do. One message alone is a card among the prose.
    pub(super) messages: bool,
    /// The reports this group's launches came back with, each as the index
    /// of the launch and of the report: the launch's row is the agent's one
    /// row, which says how the agent stands and holds what it reported, so
    /// the report draws no row of its own.
    pub(super) reports: Vec<(usize, usize)>,
    /// The listed agents this group's launches started, each drawn as that
    /// agent's one row.
    pub(super) helpers: Vec<String>,
    /// The finished exchange this group belongs to, where the work between
    /// its prompt and its answer folds under one line.
    pub(super) fold: Option<Fold>,
}

/// A group's part in a finished exchange that folds: the narration and
/// groups between a prompt and the agent's answer go under one "Worked for"
/// line once a later message follows, so a long conversation reads as what
/// was asked and what came of it. What the reader said to steer the work
/// stays in view beneath the line, above the answer. The exchange just
/// answered never folds, so what the reader is reading does not spring shut.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Fold {
    /// What the reader's choice to open the fold is stored under, beside
    /// the groups' own: the exchange's first group's key, marked as its fold.
    pub(super) key: String,
    /// The fold's line, on the exchange's first group, beneath its prompt.
    pub(super) line: Option<FoldLine>,
    /// Whether the group opens with the reader's own words, which stay in
    /// view: the exchange's prompt, or a steer. What another agent sent
    /// folds with the work it is part of.
    pub(super) asked: bool,
    /// Where among this group's prose an answer starts, which stays in view
    /// while the fold is closed. The exchange's last group holds the last
    /// one, and an earlier group the one that ended the reader's own turn,
    /// see [`first_answer`]; `None` folds all of a group's prose.
    pub(super) answer: Option<usize>,
}

/// What a fold's line says of the work under it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct FoldLine {
    /// How long the agent worked, see [`time_worked`].
    pub(super) worked: Option<u64>,
    /// The work counted by kind, as a group's line counts its steps: "Edited
    /// 2 files, ran 9 commands". Empty where the work was all narration.
    pub(super) summary: String,
    steps: usize,
    failed: usize,
    denied: usize,
    /// How the work ended where it did not simply finish: stopped, or ended
    /// without a word on how.
    outcome: Option<ToolStatus>,
}

impl FoldLine {
    /// The fold's mark, by the rule a group's follows: a failure is never
    /// hidden, and the full error mark is kept for work that all failed; a
    /// refusal is not hidden behind success, nor a stop behind finished steps.
    pub(super) fn glyph(&self) -> Option<Status> {
        if self.failed > 0 {
            return Some(if self.failed + self.denied >= self.steps {
                ToolStatus::Failed.into()
            } else {
                Status::PartlyFailed
            });
        }
        if self.denied > 0 {
            return Some(ToolStatus::Denied.into());
        }
        if let Some(outcome) = self.outcome {
            return Some(outcome.into());
        }
        (self.steps > 0).then(|| ToolStatus::Succeeded.into())
    }

    /// How the work went, where the mark alone does not say it: how many of
    /// several steps failed or were refused, then a stop or an end, as "1
    /// failed · stopped". Drawn apart from the summary, so a long summary
    /// never runs it out of the row.
    pub(super) fn state(&self) -> Option<String> {
        let counted = |count: usize, word: &str| match count {
            0 => None,
            count if count >= self.steps && self.steps > 1 => Some(format!("all {word}")),
            count => Some(format!("{count} {word}")),
        };
        let ending = match self.outcome {
            Some(outcome) if self.glyph() != Some(outcome.into()) => match outcome {
                ToolStatus::Stopped => Some("stopped".to_owned()),
                ToolStatus::Ended => Some("ended".to_owned()),
                _ => None,
            },
            _ => None,
        };
        let counts: Vec<String> = [
            counted(self.failed, "failed"),
            counted(self.denied, "denied"),
        ]
        .into_iter()
        .flatten()
        .collect();
        let parts: Vec<String> = (!counts.is_empty())
            .then(|| counts.join(", "))
            .into_iter()
            .chain(ending)
            .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// The key a fold's choice is stored under among the groups' own.
fn fold_key(head: &str) -> String {
    format!("worked:{head}")
}

impl Turn {
    /// A fast structural hash of this grouped turn, used by the transcript
    /// descriptor cache to detect unchanged turns when `turns` is regrouped.
    pub(super) fn structure_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = crate::fingerprint::hasher();
        self.hash(&mut hasher);
        hasher.finish()
    }

    /// Opens a group whose first item is `index`, taken as its prompt when
    /// `prompt` is set and as its first activity otherwise.
    fn opened<T: Borrow<Item>>(items: &[T], index: usize, prompt: bool) -> Self {
        let item = items.get(index).map(Borrow::borrow);
        Self {
            prompt: if prompt { vec![index] } else { Vec::new() },
            steps: Vec::new(),
            prose: Vec::new(),
            pauses: Vec::new(),
            running: false,
            thinking: false,
            newest_running: false,
            live: false,
            handed_back: false,
            resumed_at: None,
            continues: false,
            writing: false,
            outcome: None,
            failed: 0,
            denied: 0,
            span: item.map(Span::of).unwrap_or_default(),
            before_card: Span::default(),
            since_card: Span::default(),
            before_thoughts: Span::default(),
            key: item.map(|item| item.id.clone()).unwrap_or_default(),
            summary: String::new(),
            messages: false,
            reports: Vec::new(),
            helpers: Vec::new(),
            fold: None,
        }
    }

    /// Opens the group of the command at `index`, which ran after this
    /// group's edits and so stands beneath their cards.
    ///
    /// What the agent thought since this group's last step led to the
    /// command, so it leaves with it, and so does the time it took: listed
    /// here, it would stand above the edits it followed.
    fn continued_by<T: Borrow<Item>>(&mut self, items: &[T], index: usize) -> Self {
        let mut opened = Self::opened(items, index, false);
        opened.continues = true;
        // Thoughts after a picture stand beneath it rather than among the
        // steps, whose own thoughts and pauses came before the picture.
        if self.prose.is_empty() {
            opened.steps = trailing_thoughts(&mut self.steps);
            let kept = self.steps.len();
            let since = self.pauses.partition_point(|pause| pause.after < kept);
            opened.pauses = self.pauses.split_off(since);
            for pause in &mut opened.pauses {
                pause.after -= kept;
            }
        } else {
            opened.steps = trailing_thoughts(&mut self.prose);
        }
        let kept = || {
            self.prompt
                .iter()
                .copied()
                .chain(self.steps.iter().chain(&self.prose).map(|p| p.index))
        };
        let since = kept().max().map_or(index, |last| last + 1);
        let end = kept().filter_map(|at| items[at].borrow().at).max();
        self.span.end = end;
        for item in items[since..index].iter().map(Borrow::borrow) {
            if matches!(item.content, ItemContent::Text { thinking: true, .. }) {
                opened.span.takes_in(Span::of(item));
            }
        }
        opened
    }

    /// The glyph and tone a collapsed strip reports for this group.
    ///
    /// A live group reports that it is live, whatever its finished steps did:
    /// a reader deciding whether to wait needs that before they need a
    /// verdict, and the step that failed still says so on its own row.
    ///
    /// A failure is never hidden, but the full error mark is kept for a
    /// group in which every step failed; where others did not, the mark is
    /// the partial one, so a strip with one failure among many steps does not
    /// look like one in which nothing worked.
    ///
    /// `None` when nothing has reported a status at all, which is the opening
    /// seconds of most groups: the first thing a provider sends is reasoning,
    /// and reasoning carries no status. Claiming success there - which a
    /// checkmark does - is a claim about work that has not happened yet.
    pub(super) fn glyph(&self) -> Option<Status> {
        if self.running {
            return Some(ToolStatus::Running.into());
        }
        if self.partly_failed() {
            return Some(Status::PartlyFailed);
        }
        // A refusal is not hidden behind later success, nor behind a stop
        // or an unreported end. Work still waiting on the background keeps
        // its mark, since the group has not finished.
        if self.denied > 0 && self.failed == 0 && self.outcome != Some(ToolStatus::Waiting) {
            return Some(ToolStatus::Denied.into());
        }
        self.outcome.map(Status::from)
    }

    /// Whether some of the group's steps failed and others went through.
    /// Refused steps did not, so failures and refusals that cover every
    /// step keep the full error mark.
    fn partly_failed(&self) -> bool {
        self.failed > 0 && self.failed + self.denied < self.work().count()
    }

    /// The group's steps that did something, without the thoughts listed
    /// among them: what its line counts and names.
    pub(super) fn work(&self) -> impl Iterator<Item = &Placed> {
        self.steps
            .iter()
            .filter(|placed| placed.slot != Slot::Thinking)
    }

    /// Summary line for the given subset of work steps (e.g. excluding edits
    /// already rendered beneath the strip as canonical edit diff cards).
    pub(super) fn summarize_work<'c, T: Borrow<Item>>(
        &self,
        work: &[Placed],
        items: &[T],
        presented: &impl Presented<'c>,
    ) -> String {
        let mut summary = match work {
            [] => return String::new(),
            [only] => match items.get(only.index).map(Borrow::borrow) {
                Some(item) => headline(if let Some(coordinated) = presented.coordinated(item) {
                    coordinated.summary()
                } else if let ItemContent::Tool {
                    name,
                    input,
                    status,
                    ..
                } = &item.content
                {
                    match presented.titled(item) {
                        Some(title) => title.line(),
                        None => Title::of(name, input, *status).line(),
                    }
                } else if let Some(said) = presented.read_command(item) {
                    said.line()
                } else {
                    let (verb, label) = step_title(&item.content, None);
                    if verb.is_empty() {
                        label.into_owned()
                    } else {
                        format!("{verb} {label}")
                    }
                }),
                None => "1 step".to_owned(),
            },
            steps => summarize_steps(
                steps,
                items,
                presented,
                self.failed + self.denied > 0,
                self.denied >= steps.len(),
            )
            .unwrap_or_else(|| format!("{} steps", steps.len())),
        };
        summary.push_str(&self.state_suffix());
        summary
    }

    /// When this stretch of work began, if any of its items carried a stamp.
    pub(super) fn started_at(&self) -> Option<u64> {
        self.span.start
    }

    /// How long this stretch of work has taken, in milliseconds.
    ///
    /// A finished group spans its earliest start to its latest update. A running
    /// one is measured to `now`, so the strip counts up for as long as the
    /// agent is working rather than reporting the age of its most recent
    /// frame. `None` where the store has no stamp for either end, which is how
    /// a transcript written before items carried one still renders.
    pub(super) fn working_for(&self, now: u64) -> Option<u64> {
        let start = self.span.start?;
        let end = if self.running { now } else { self.span.end? };
        Some(end.saturating_sub(start))
    }

    /// Timers use the same compact seconds/minutes notation as reasoning and
    /// individual steps. The retained cache shares the running timer cadence.
    pub(super) fn duration_label(&self, now: u64) -> Option<String> {
        self.working_for(now)
            .and_then(super::disclosure::shown_duration)
    }

    /// Fills in the summary once the group's membership is final.
    fn describe<'c, T: Borrow<Item>>(&mut self, items: &[T], presented: &impl Presented<'c>) {
        // Messages say whom they went to, what they said, and how they
        // stand together, which counts what did not go first.
        if self.messages {
            let sent = self
                .steps
                .iter()
                .filter_map(|placed| {
                    let item = items.get(placed.index)?.borrow();
                    Some((item, presented.coordinated(item)?))
                })
                .flat_map(|(item, coordinated)| {
                    coordinated.steps().iter().map(move |step| (item, step))
                });
            if let Some(run) = MessageRun::of(sent, &|_| None) {
                self.summary = run.line();
                return;
            }
        }
        // A single step names itself, because "1 step" tells the reader
        // nothing they could not see from the row's absence. Several steps are
        // counted, with a failure called out, because that is the one thing a
        // collapsed strip must not hide.
        let work: Vec<Placed> = self.work().copied().collect();
        self.summary = match work.as_slice() {
            // A group that did no work draws no strip, so it needs no line.
            [] => return,
            [only] => match items.get(only.index).map(Borrow::borrow) {
                Some(item) => headline(if let Some(coordinated) = presented.coordinated(item) {
                    coordinated.summary()
                } else if let ItemContent::Tool {
                    name,
                    input,
                    status,
                    ..
                } = &item.content
                {
                    // A call whose presentation is not formed yet, as
                    // one that just changed, is read here once.
                    match presented.titled(item) {
                        Some(title) => title.line(),
                        None => Title::of(name, input, *status).line(),
                    }
                } else if let Some(said) = presented.read_command(item) {
                    said.line()
                } else {
                    let (verb, label) = step_title(&item.content, None);
                    if verb.is_empty() {
                        label.into_owned()
                    } else {
                        format!("{verb} {label}")
                    }
                }),
                None => "1 step".to_owned(),
            },
            steps => summarize_steps(
                steps,
                items,
                presented,
                self.failed + self.denied > 0,
                self.denied >= steps.len(),
            )
            .unwrap_or_else(|| format!("{} steps", steps.len())),
        };
        self.summary.push_str(&self.state_suffix());
    }

    /// How the group stands, as the end of its summary line.
    pub(super) fn state_suffix(&self) -> Cow<'static, str> {
        // Still working outranks how the finished steps went, because a
        // reader deciding whether to wait needs that first. The row's mark
        // says it, beside the counting time, so the words do not.
        if self.running {
            return Cow::Borrowed("");
        }
        // Several steps say how many of them failed or were refused, after
        // the line that counted them: "Ran 3 commands · 1 failed", and
        // "all failed" where none went otherwise. How the group stands is
        // its row's mark, so its words say it only where the mark tells
        // something else: "Ran 2 commands · 1 failed · stopped", whose mark
        // is the partial failure's. A lone step's failure or refusal is its
        // mark's alone.
        let marked = self.glyph() == self.outcome.map(Status::from);
        let ending = match self.outcome {
            _ if marked => "",
            Some(ToolStatus::Stopped) => " · stopped",
            Some(ToolStatus::Ended) => " · ended",
            Some(ToolStatus::Waiting) => " · waiting on background work",
            Some(ToolStatus::Failed)
            | Some(ToolStatus::Denied)
            | Some(ToolStatus::Running)
            | Some(ToolStatus::Succeeded)
            | None => "",
        };
        let steps = self.work().count();
        if steps > 1 {
            let counted = |count: usize, word: &str| match count {
                0 => None,
                count if count >= steps => Some(format!("all {word}")),
                count => Some(format!("{count} {word}")),
            };
            let counts = [
                counted(self.failed, "failed"),
                counted(self.denied, "denied"),
            ];
            let counts: Vec<String> = counts.into_iter().flatten().collect();
            if !counts.is_empty() {
                return Cow::Owned(format!(" · {}{ending}", counts.join(", ")));
            }
        }
        Cow::Borrowed(ending)
    }

    /// Whether nothing has happened in this group since its prompt.
    ///
    /// A user message's remaining parts are what this is for: they arrive as
    /// separate items, and each one would otherwise open a group of its own.
    fn awaiting_activity(&self) -> bool {
        self.steps.is_empty() && self.prose.is_empty()
    }

    /// Extends the group's span to take in an item's stamp.
    ///
    /// The earliest start and latest observation the group actually has. Resumed
    /// history reaches the store unstamped, and a group that mixes it with live work should report
    /// the span it can account for rather than nothing at all.
    fn spans(&mut self, item: &Item) {
        self.since_card.takes_in(Span::of(item));
        self.span.takes_in(Span::of(item));
    }

    fn observe(&mut self, status: Option<ToolStatus>) {
        match status {
            Some(ToolStatus::Running) => self.running = true,
            Some(ToolStatus::Failed) => {
                self.failed += 1;
                self.outcome = Some(ToolStatus::Failed);
            }
            Some(status) => {
                if status == ToolStatus::Denied {
                    self.denied += 1;
                }
                if self.outcome != Some(ToolStatus::Failed) {
                    self.outcome = Some(status);
                }
            }
            None => {}
        }
    }
}

/// Consecutive reasoning with nothing to read, inside a group's steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Pause {
    /// How many of the group's steps came before it.
    pub(super) after: usize,
    /// The first thought's index into the snapshot's item list, which names
    /// the pause's row.
    pub(super) index: usize,
    /// How long the agent thought, from the first thought's start to the
    /// last one's latest observation.
    pub(super) millis: u64,
}

impl Pause {
    /// Shorter thinking is the ordinary gap between steps; it stays as
    /// hidden as the thoughts themselves.
    pub(super) const SHOWN_FROM_MS: u64 = 2_000;
}

/// A run of hidden thoughts being gathered into a [`Pause`].
#[derive(Debug, Clone, Copy)]
struct Thinking {
    lies: Lies,
    after: usize,
    index: usize,
    span: Span,
}

/// Where a run of hidden thoughts is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lies {
    /// Among the steps of the group at this index.
    Among(usize),
    /// At the head of the strip of the work it led to, once the agent had
    /// handed control back.
    Ahead,
    /// Nowhere: it followed its group's prose, below the strip.
    Unlisted,
}

impl Thinking {
    fn pause(self) -> Option<Pause> {
        let millis = self.span.end?.saturating_sub(self.span.start?);
        (millis >= Pause::SHOWN_FROM_MS).then_some(Pause {
            after: self.after,
            index: self.index,
            millis,
        })
    }
}

/// When some work happened: its earliest start and latest observation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
struct Span {
    start: Option<u64>,
    end: Option<u64>,
}

impl Span {
    fn of(item: &Item) -> Self {
        Self {
            start: item.started_at.or(item.at),
            end: item.at,
        }
    }

    fn takes_in(&mut self, other: Span) {
        self.start = match (self.start, other.start) {
            (Some(own), Some(other)) => Some(own.min(other)),
            (own, other) => own.or(other),
        };
        self.end = self.end.max(other.end);
    }
}

/// Whether `item` is a succeeded file edit rendered directly as its canonical
/// edit diff card (`TurnPart::Edits` in the main transcript, or an inline edit
/// card in a subagent transcript) rather than duplicated inside a tool group.
///
/// Claude's draft of a plan is an ordinary step instead: the plan it proposes
/// shows the same text, formatted, right below. The step still opens to the edit.
pub(super) fn is_carded_edit(item: &Item) -> bool {
    matches!(
        &item.content,
        ItemContent::Changes {
            changes,
            status: ToolStatus::Succeeded,
        } if !changes.iter().all(|change| chat::plan::is_draft(&change.path))
    )
}

/// Whether `item` changes files, so that a card may show it once it
/// succeeds. Claude's adapter turns an edit that failed back into the tool
/// call it was, and Oh My Pi's edits are their tool calls until they end. A
/// plan's draft has no card; see [`is_carded_edit`].
fn edits_files(item: &Item) -> bool {
    match &item.content {
        ItemContent::Changes { changes, .. } => !changes
            .iter()
            .all(|change| chat::plan::is_draft(&change.path)),
        ItemContent::Tool { name, .. } => ["edit", "multiedit", "write"]
            .iter()
            .any(|edit| name.eq_ignore_ascii_case(edit)),
        _ => false,
    }
}

/// Whether `command`, which came after `edit`, stands beneath its card.
///
/// It does so while the edit is still under way, as when the agent asked
/// for both at once, so that the edit succeeding does not move it. An edit
/// that ended without a card does not part the work, unless the command was
/// already there beneath it: it then stays where the reader saw it.
fn stands_beneath(edit: &Item, command: &Item) -> bool {
    edits_files(edit)
        && (is_carded_edit(edit)
            || edit.content.status() == Some(ToolStatus::Running)
            || edit
                .at
                .zip(command.started_at)
                .is_some_and(|(ended, listed)| listed < ended))
}

/// Whether the shell command `item` does more than read, search or list, as
/// a test does.
fn runs_something<'c>(item: &Item, presented: &impl Presented<'c>) -> bool {
    match (&item.content, presented.reading(item)) {
        (_, Some(reading)) => reading.kind == Kind::Run,
        (ItemContent::Command { command, .. }, None) => {
            command_reading::read(command).kind == Kind::Run
        }
        _ => false,
    }
}

/// Takes the thoughts at the end of `placed` out of it.
fn trailing_thoughts(placed: &mut Vec<Placed>) -> Vec<Placed> {
    let from = placed
        .iter()
        .rposition(|placed| placed.slot != Slot::Thinking)
        .map_or(0, |at| at + 1);
    placed.split_off(from)
}

/// Draws the thought a turn ended on beneath its steps, where the turn has no
/// answer, as when the reader stopped it. It is the last the agent made of its
/// work, which would otherwise go under the line that counts the steps.
///
/// A turn ends where it was stopped, or the reader's next message begins
/// another, and the newest one where `over`.
fn keep_last_thoughts<T: Borrow<Item>>(turns: &mut [Turn], items: &[T], over: bool) {
    for at in 0..turns.len() {
        let ended = match turns.get(at + 1) {
            Some(next) => {
                let asked = |&index: &usize| items[index].borrow().reader_message();
                next.prompt.iter().any(asked) && !steers(next, items)
            }
            None => over,
        };
        let turn = &mut turns[at];
        let notice = |placed: &Placed| items[placed.index].borrow().role == Role::System;
        let stopped = |placed: &Placed| chat::ends_turn(&items[placed.index].borrow().content);
        if !(ended || turn.prose.iter().any(stopped))
            || turn.messages
            || turn.running
            || turn.outcome == Some(ToolStatus::Waiting)
            || !turn.prose.iter().all(notice)
        {
            continue;
        }
        let last = trailing_thoughts(&mut turn.steps);
        for pause in &mut turn.pauses {
            pause.after = pause.after.min(turn.steps.len());
        }
        turn.prose.splice(..0, last);
    }
}

/// Whether the agent has said something after `turn`'s steps: anything
/// among its prose but thoughts and pictures, which work after them joins.
fn said<T: Borrow<Item>>(turn: &Turn, items: &[T]) -> bool {
    turn.prose.iter().any(|placed| {
        placed.slot != Slot::Thinking
            && !matches!(
                items[placed.index].borrow().content,
                ItemContent::Image { .. }
            )
    })
}

/// Whether the agent is addressing the reader with this item.
///
/// The answer, not its narration and not its reasoning: those are part of the
/// work rather than a report on it. Their consecutive text chunks stay
/// together; a later tool starts a new chronological group.
fn speaks(item: &Item) -> bool {
    matches!(
        (item.role, &item.content),
        (
            Role::Assistant,
            ItemContent::Text {
                thinking: false,
                phase: Phase::Final,
                ..
            }
        )
    )
}

/// The title and outcome of a background command's notice, as the chat host
/// heads it: `Run the tests · failed (exit 2)`, or `Background command
/// finished` for a command it has no description of.
pub(super) fn command_outcome(heading: &str) -> Option<(&str, &str)> {
    let (title, outcome) = heading
        .strip_prefix("Background command ")
        .map(|outcome| ("Background command", outcome))
        .or_else(|| heading.rsplit_once(" · "))?;
    let known = matches!(outcome, "finished" | "stopped" | "failed")
        || outcome
            .strip_prefix("failed (exit ")
            .and_then(|code| code.strip_suffix(')'))
            .and_then(|code| code.parse::<i32>().ok())
            .is_some();
    known.then_some((title, outcome))
}

/// Whether `items[index]` is the notice that a background command ended
/// whose launch is among the steps of the last of `turns`, or of the groups
/// it continues, with a row that already shows the same ending. The notice
/// names the command by what was run, or by its description when the chat
/// host knew no more; the latest launch so named is the one it is taken to
/// settle.
///
/// While a turn goes on, Claude Code can tell of one command ending twice:
/// as it ends, and again as the news reaches the model. Drawn, the notice
/// then appeared twice between the steps it split apart.
fn settles_launch_in<T: Borrow<Item>>(turns: &[Turn], items: &[T], index: usize) -> bool {
    let ItemContent::Delivery {
        kind: chat::DeliveryKind::Notice,
        from,
        summary,
        body,
        ..
    } = &items[index].borrow().content
    else {
        return false;
    };
    let ran = body.trim();
    let Some((_, outcome)) = command_outcome(summary) else {
        return false;
    };
    if !from.is_empty() || ran.is_empty() {
        return false;
    }
    let Some(first) = turns.iter().rposition(|turn| !turn.continues) else {
        return false;
    };
    turns[first..]
        .iter()
        .rev()
        .flat_map(|turn| turn.steps.iter().rev())
        .find_map(|step| match &items[step.index].borrow().content {
            ItemContent::Command {
                action: chat::CommandAction::Run,
                command,
                label,
                status,
                exit_code,
                ..
            } if command.trim() == ran || label.trim() == ran => Some((*status, *exit_code)),
            _ => None,
        })
        .is_some_and(|(status, exit_code)| shows_outcome(outcome, status, exit_code))
}

/// Whether a command row with `status` and `exit_code` says what a notice's
/// `outcome` does. A row that ended some other way, or with no outcome, leaves
/// the notice as the only record of how the command ended.
fn shows_outcome(outcome: &str, status: ToolStatus, exit_code: Option<i32>) -> bool {
    match outcome {
        "finished" => status == ToolStatus::Succeeded,
        "stopped" => status == ToolStatus::Stopped,
        "failed" => status == ToolStatus::Failed,
        failed => {
            let code = failed
                .strip_prefix("failed (exit ")
                .and_then(|code| code.strip_suffix(')'))
                .and_then(|code| code.parse::<i32>().ok());
            status == ToolStatus::Failed && code.is_some() && code == exit_code
        }
    }
}

/// Whether a group is still taking steps, and if not, what closed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Open {
    /// Steps, narration and reasoning join the current group.
    Taking,
    /// The agent spoke to the reader. More speech joins the same group,
    /// because one answer reaches the transcript as several text items and a
    /// boundary between them would claim there was work in between; anything
    /// else starts a new group.
    Spoke,
    /// The reader was asked something, or nothing has started yet. Whatever
    /// comes next starts a new group.
    Closed,
}

/// Splits `items` into groups of work, preserving their order.
///
/// A user message opens a group, and so does the first activity after the
/// agent last handed control back. The group runs until the agent says
/// something to the reader or asks them something; tool calls, commands,
/// reasoning and narration join the group that is open. A tool after prose
/// opens another group, so the tool strip never jumps ahead of earlier text.
/// So does a command that runs something after an edit: a group's edits are
/// drawn as cards beneath its other steps, and a test in that group would
/// read as having run before the edit it tested. Reads, searches and more
/// edits stay in the edit's group, so ordinary editing is not cut up. While
/// the agent writes a command after an edit, it is left out, so that its row
/// is first drawn where it stays.
///
/// The item that closes a group is the last item *in* that group rather than
/// the first item of the next one, because that is the order the view draws:
/// what was asked, what was done, then what came of it. A group therefore
/// reads as one block of work and the sentence it produced.
///
/// `asked_after` holds the ids of items the reader was asked something after.
/// A question never enters the transcript and disappears the moment it is
/// answered, so the boundary it creates has to be remembered by the caller;
/// without that, answering a question would silently merge the work before it
/// with the work after.
///
/// Consecutive user messages with no activity between them share one group.
/// They have to, because a prompt carrying attachments arrives as one item per
/// content part and each part is a `Role::User` item; grouping them by arrival
/// would detach the agent's work from the message that caused it and print an
/// "attachment" bubble as though the reader had sent it alone. Two messages
/// the reader genuinely sent back to back land in one group as well, which is
/// right for the same reason: there is no activity between them to attribute.
///
/// `presented` reads what an item did to work with other agents, where a
/// message or a launch is drawn as a card among the prose rather than as a
/// step, and the titles that name a group of one tool call. It also says
/// where a message must not join the prompt before it, as when that prompt
/// failed and its notice, kept outside `items`, is drawn after its group.
///
/// An agent's report on the work a launch among `items` gave it is folded
/// into that launch, whose row is the agent's one row: it says how the agent
/// stands, opens its transcript and holds what it reported. Drawn apart, the
/// report listed every helper twice. Folded, it is no message that starts
/// other work either: what the agent goes on to do once it reads the report
/// opens a group of its own, as work after an answer does. A notice that
/// only says the agent ended goes with it, since the row says so. A report
/// whose launch is not among `items`, or that answers a later message to its
/// agent, keeps its row, as does a notice with something to say.
pub(super) fn group<'c, T: Borrow<Item>>(
    items: &[T],
    asked_after: &HashSet<String>,
    presented: impl Presented<'c>,
) -> Vec<Turn> {
    let coordinated = |item: &Item| presented.coordinated(item);
    // A notice kept outside `items` is drawn after its prompt's group, so a
    // later message joining that group would put the old notice below it.
    let follows_retained_notice = |turn: &Turn, incoming: &Item| {
        turn.prompt
            .iter()
            .rev()
            .map(|&index| items[index].borrow())
            .find(|prompt| !matches!(prompt.content, ItemContent::Delivery { .. }))
            .is_some_and(|typed| presented.separates(typed, incoming))
    };
    let mut turns: Vec<Turn> = Vec::new();
    let mut state = Open::Closed;
    // Whether the agent went on after what it said last with something that
    // draws nothing, so that those words ended no turn.
    let mut worked_on = false;
    let mut newest_running = None;
    // The newest group that holds an edit. Only a command after one looks
    // through its group's steps.
    let mut edited: Option<usize> = None;
    // Reasoning that draws nothing still took time. While a group is taking
    // work, it counts toward that group; once the agent has handed control
    // back, by speaking or asking, toward the group the work it led to opens.
    let mut unplaced: Option<Span> = None;
    // The hidden thoughts since the last drawn item, and the group whose
    // steps they fall among; a drawn item ends the run.
    let mut thinking: Option<Thinking> = None;
    // The group a hidden thought at the very end was counted toward.
    let mut thinking_in = None;
    // Each listed agent a launch started, by the launch's index, until its
    // report comes back or a message gives it other work; and each whose
    // report has come back, until a message gives it other work.
    let mut launched: HashMap<&'c str, usize> = HashMap::new();
    let mut reported: HashSet<&'c str> = HashSet::new();
    let mut reports: HashMap<usize, usize> = HashMap::new();
    // The listed agent each launch started, by the launch's index.
    let mut rows: HashMap<usize, &'c str> = HashMap::new();
    for (index, item) in items.iter().map(Borrow::borrow).enumerate() {
        if let Some(agent) = presented
            .reported_by(item)
            .filter(|_| !asked_after.contains(item.id.as_str()))
        {
            let folds = match &item.content {
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Report,
                    ..
                } => launched.remove(agent).map(|launch| {
                    reports.insert(launch, index);
                    reported.insert(agent);
                }),
                // That the agent ended, with nothing to say, is what its
                // row already shows: either before its report, or after a
                // report it handed back itself.
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Notice,
                    body,
                    ..
                } if body.is_empty()
                    && (launched.contains_key(agent) || reported.contains(agent)) =>
                {
                    Some(())
                }
                _ => None,
            };
            if folds.is_some() {
                // Its agent's report is not what the agent says next: that
                // starts other work, as anything after an answer does.
                if state == Open::Spoke {
                    if let Some(turn) = turns.last_mut() {
                        turn.handed_back = !worked_on;
                        turn.resumed_at = Span::of(item).start;
                    }
                    state = Open::Closed;
                }
                continue;
            }
        }
        if let Some(step) = coordinated(item) {
            if let Some(agent) = presented.launches(item) {
                launched.insert(agent, index);
                rows.insert(index, agent);
            } else if step.is_message() {
                for address in step.steps().iter().flat_map(|sent| &sent.reading.subagents) {
                    let agent = presented.listed(address).unwrap_or(address);
                    launched.remove(agent);
                    reported.remove(agent);
                }
            }
        }
        // A background command that ends while the agent works on, launched
        // among the steps of the group it lands in, says nothing that row
        // does not show by then, so it is neither drawn nor treated as a
        // message that starts other work. Once the agent has handed back,
        // the notice is what it resumed for, and opens that work as any
        // message does.
        if state == Open::Taking
            && !asked_after.contains(item.id.as_str())
            && settles_launch_in(&turns, items, index)
        {
            continue;
        }
        // The inspector shows what the agent's plan now says, so its call
        // publishing the plan would only say "Updated the plan" again. A
        // question asked after it still ends the group, so that call stays.
        if presented.publishes_plan(item) && !asked_after.contains(item.id.as_str()) {
            worked_on = true;
            continue;
        }
        let asked = asked_after.contains(item.id.as_str());
        // Whether this is a command that goes beneath the edits before it.
        let after_edit = state == Open::Taking
            && edited.is_some_and(|at| at + 1 == turns.len())
            && matches!(
                item.content,
                ItemContent::Command {
                    action: chat::CommandAction::Run,
                    ..
                }
            )
            && !coordinated(item).is_some_and(Coordinated::is_card)
            && turns.last().is_some_and(|turn| {
                !said(turn, items)
                    && turn
                        .steps
                        .iter()
                        .any(|step| stands_beneath(items[step.index].borrow(), item))
            });
        // Until it is whole it may yet be either a read, which stays with
        // the edits, or a run, which goes beneath them.
        if after_edit && presented.being_written(item) {
            if let Some(turn) = turns.last_mut() {
                turn.writing = true;
            }
            continue;
        }
        let follows_edit = after_edit && runs_something(item, &presented);
        thinking_in = None;
        let asked_about = presented.asked_about(item);
        if asked_about || !renders(&item.content) {
            worked_on |= asked_about;
            if matches!(item.content, ItemContent::Text { thinking: true, .. }) {
                worked_on = true;
                let open = turns.len().checked_sub(1).filter(|_| state == Open::Taking);
                let (lies, after) = match open {
                    Some(at) => {
                        let turn = &mut turns[at];
                        turn.spans(item);
                        // Thinking after the group's prose fell below its
                        // strip, so the strip neither lists it nor counts on
                        // through it: the work it leads to opens below.
                        let lies = if turn.prose.is_empty() {
                            thinking_in = Some(at);
                            Lies::Among(at)
                        } else {
                            Lies::Unlisted
                        };
                        (lies, turn.steps.len())
                    }
                    None => {
                        unplaced.get_or_insert_default().takes_in(Span::of(item));
                        (Lies::Ahead, 0)
                    }
                };
                thinking
                    .get_or_insert(Thinking {
                        lies,
                        after,
                        index,
                        span: Span::default(),
                    })
                    .span
                    .takes_in(Span::of(item));
            }
            // A question asked after it still ends the group, though the
            // item draws nothing, and ends the thinking listed in it: the
            // reader's answer was not.
            if asked {
                state = Open::Closed;
                if let Some(Thinking {
                    lies: Lies::Among(at),
                    ..
                }) = thinking
                {
                    turns[at].pauses.extend(thinking.and_then(Thinking::pause));
                }
                thinking = None;
                // The agent is waiting on the reader now, not thinking.
                thinking_in = None;
                // Nor is thinking before the question part of the work the
                // answer leads to: that work starts once the reader answers.
                unplaced = None;
            }
            continue;
        }
        // Thinking among a group's steps lies where it fell, whatever group
        // this item goes on to join.
        let ahead = thinking.take().and_then(|run| match run.lies {
            Lies::Among(at) => {
                turns[at].pauses.extend(run.pause());
                None
            }
            Lies::Ahead => run.pause(),
            Lies::Unlisted => None,
        });
        // A message from outside this stretch of work - the reader's own
        // prompt, a steering message, anything the harness delivers on their
        // behalf - is a new instruction, so the work that follows it is
        // attributed to it and not to whatever was running when it landed.
        if item.role == Role::User && !item.content.is_step() {
            // Thinking before the reader's next message was not work on it.
            unplaced = None;
            if state == Open::Spoke
                && matches!(item.content, ItemContent::Delivery { .. })
                && let Some(turn) = turns.last_mut()
            {
                turn.handed_back = !worked_on;
                turn.resumed_at = Span::of(item).start;
            }
            match turns.last_mut() {
                Some(turn)
                    if state == Open::Taking
                        && turn.awaiting_activity()
                        && !follows_retained_notice(turn, item) =>
                {
                    turn.prompt.push(index);
                    turn.spans(item);
                }
                _ => turns.push(Turn::opened(items, index, true)),
            }
            state = if asked { Open::Closed } else { Open::Taking };
            continue;
        }
        let speech = speaks(item);
        let slot = if coordinated(item).is_some_and(Coordinated::is_card) {
            Slot::Card
        } else {
            slot_of(item)
        };
        // Messages one after another fold into a group of their own, as the
        // steps between two stretches of prose do. The first was drawn as a
        // card until the second came, so it leaves the prose for that
        // group, which it names; one that opened its group becomes that
        // group. Anything drawn between them keeps them apart, so the
        // timeline stays in the order it happened.
        let message = slot == Slot::Card && coordinated(item).is_some_and(Coordinated::is_message);
        // Moves the message card drawn last into a run of messages of its
        // own, which the messages after it join.
        let fold_into_run = |turns: &mut Vec<Turn>| {
            let Some(turn) = turns.last_mut() else {
                return;
            };
            if !turn.prose.last().is_some_and(|placed| {
                placed.slot == Slot::Card
                    && coordinated(items[placed.index].borrow())
                        .is_some_and(Coordinated::is_message)
            }) {
                return;
            }
            let first = turn.prose.pop().expect("the message drawn last");
            let lone = turn.prompt.is_empty() && turn.steps.is_empty() && turn.prose.is_empty();
            if !lone {
                // The group's time ends where it did before the message;
                // the message, and what came after it, start the run's.
                let since = turn.since_card;
                turn.span = turn.before_card;
                turns.push(Turn::opened(items, first.index, false));
                turns.last_mut().expect("the run").span.takes_in(since);
            }
            let run = turns.last_mut().expect("a group is open");
            run.messages = true;
            run.steps.push(first);
            let sent = items[first.index].borrow();
            run.observe(
                sent.content
                    .status()
                    .zip(coordinated(sent))
                    .map(|(status, sent)| sent.status(status)),
            );
        };
        if message && state == Open::Taking {
            fold_into_run(&mut turns);
        }
        // A message joins the messages before it; anything else drawn as a
        // step after them is other work, with a group of its own.
        let joins_messages = turns
            .last()
            .is_some_and(|turn| turn.messages && turn.prose.is_empty())
            && state == Open::Taking;
        // Thoughts after the messages do not make a step one of them.
        let leaves_messages = slot == Slot::Step
            && state == Open::Taking
            && turns.last().is_some_and(|turn| {
                turn.messages
                    && turn
                        .prose
                        .iter()
                        .all(|placed| placed.slot == Slot::Thinking)
            });
        let joins_messages = message && joins_messages;
        // Each rendered group is prompt, contiguous tools, then prose. A tool
        // arriving after any visible prose must start another group; otherwise
        // the view would move it ahead of that earlier reasoning or narration.
        // Pictures are the exception: an image is what a step produced, such
        // as a screenshot it read, so the next step joins the same group and
        // its picture joins the same gallery, beneath the rows that made them.
        //
        // Reasoning the reader can read is part of the work, as hidden
        // reasoning is: a thought between two commands is listed among the
        // group's steps rather than drawn as prose that splits it, which is
        // what turned a long stretch of work into a column of one-step rows,
        // one per thought.
        let resumes_tools =
            slot == Slot::Step && turns.last().is_some_and(|turn| said(turn, items));
        if follows_edit && let Some(turn) = turns.last_mut() {
            let opened = turn.continued_by(items, index);
            turns.push(opened);
        } else if state == Open::Closed
            || (state == Open::Spoke && !speech)
            || resumes_tools
            || leaves_messages
        {
            // The thoughts that led to this work, after what the agent said
            // last, open its group rather than trailing the words before.
            let led = match turns.last_mut() {
                Some(turn) if resumes_tools || leaves_messages => {
                    let led = trailing_thoughts(&mut turn.prose);
                    // Their time leaves with them.
                    if !led.is_empty() {
                        turn.span = turn.before_thoughts;
                    }
                    led
                }
                _ => Vec::new(),
            };
            let mut opened = Turn::opened(items, index, false);
            for placed in &led {
                opened.span.takes_in(Span::of(items[placed.index].borrow()));
            }
            opened.steps = led;
            turns.push(opened);
        }
        // `turns` is non-empty: the branch above pushes when it would be, and
        // the states that skip it only occur once a group exists.
        let at = turns.len() - 1;
        let turn = turns.last_mut().expect("a group is open");
        // Thinking once the agent had spoken counts toward the work it led
        // to, and so opens that work's strip.
        if slot == Slot::Step
            && turn.steps.is_empty()
            && let Some(pause) = ahead
        {
            turn.pauses.push(pause);
        }
        let status = item.content.status();
        match coordinated(item) {
            // A message among messages counts toward their group. Its row
            // says how it stands in words, as a card does, so it leaves the
            // activity indicator to running steps.
            Some(step) if joins_messages => {
                turn.observe(status.map(|status| step.status(status)));
            }
            // A card shows how it went itself; the strip summarizes only the
            // steps it collapses, so a refused message beside a lookup does
            // not mark the lookup failed. Still waiting on one keeps the
            // group working, which is counted once the cards have settled
            // where they are drawn.
            Some(_) if slot == Slot::Card => {}
            coordinated => {
                let status = match coordinated {
                    Some(step) => status.map(|status| step.status(status)),
                    None => status,
                };
                if slot == Slot::Step && status == Some(ToolStatus::Running) {
                    newest_running = Some(at);
                }
                turn.observe(status);
            }
        }
        let before = turn.span;
        turn.spans(item);
        let thought = unplaced.take();
        if let Some(thought) = thought {
            turn.span.takes_in(thought);
        }
        if slot == Slot::Card && !joins_messages {
            // A message drawn as a card may yet leave for a run of its own,
            // taking its time and the thinking that led to it.
            turn.before_card = before;
            turn.since_card = Span::of(item);
            turn.since_card.takes_in(thought.unwrap_or_default());
        }
        // Thoughts drawn after the group's steps, with nothing else after
        // them, came between those steps and this one.
        if slot == Slot::Step && !turn.messages {
            let from = turn
                .prose
                .iter()
                .rposition(|placed| placed.slot != Slot::Thinking)
                .map_or(0, |at| at + 1);
            if from < turn.prose.len()
                && turn.prose[..from].iter().all(|placed| {
                    matches!(
                        items[placed.index].borrow().content,
                        ItemContent::Image { .. }
                    )
                })
            {
                let led = turn.prose.split_off(from);
                turn.steps.extend(led);
            }
        }
        // A thought while the group is at work, with nothing drawn after its
        // steps, is listed among them.
        let among_steps = slot == Slot::Thinking
            && state == Open::Taking
            && !turn.messages
            && !turn.steps.is_empty()
            && turn.prose.is_empty();
        match slot {
            Slot::Thinking if among_steps => turn.steps.push(Placed { index, slot }),
            Slot::Step => {
                turn.steps.push(Placed { index, slot });
                if edits_files(item) {
                    edited = Some(at);
                }
            }
            Slot::Card if joins_messages => turn.steps.push(Placed { index, slot }),
            Slot::Thinking | Slot::Commentary | Slot::Prose | Slot::Card => {
                if slot == Slot::Thinking
                    && turn
                        .prose
                        .last()
                        .is_none_or(|placed| placed.slot != Slot::Thinking)
                {
                    turn.before_thoughts = before;
                }
                turn.prose.push(Placed { index, slot })
            }
        }
        // Several messages one command sent are a run of messages by
        // themselves, as the same messages sent one call at a time are.
        if message
            && !joins_messages
            && coordinated(item).is_some_and(|sent| sent.steps().len() > 1)
        {
            fold_into_run(&mut turns);
        }
        state = if asked {
            Open::Closed
        } else if speech {
            worked_on = false;
            Open::Spoke
        } else {
            Open::Taking
        };
    }
    // A thought still being written as the newest item keeps the group it
    // is listed in at work.
    if presented.working()
        && let Some(turn) = turns.last_mut()
        && turn
            .steps
            .last()
            .is_some_and(|placed| placed.slot == Slot::Thinking && placed.index + 1 == items.len())
    {
        turn.running = true;
    }
    // Thinking that is still going on keeps its group's clock running,
    // though it draws nothing and its steps have finished.
    if presented.working()
        && let Some(turn) = thinking_in.and_then(|at| turns.get_mut(at))
    {
        turn.running = true;
        turn.thinking = true;
    }
    // Thinking at the end of a group that is still going on is what the
    // working indicator shows; once it is over, it closes the strip.
    if let Some(run) = thinking
        && let Lies::Among(at) = run.lies
        && !(presented.working() && thinking_in.is_some())
    {
        turns[at].pauses.extend(run.pause());
    }
    keep_last_thoughts(
        &mut turns,
        items,
        presented.at_rest() && state != Open::Closed,
    );
    if !rows.is_empty() {
        for turn in &mut turns {
            for placed in turn.prose.iter().chain(&turn.steps) {
                if let Some(&agent) = rows.get(&placed.index) {
                    turn.helpers.push(agent.to_owned());
                }
                if let Some(&report) = reports.get(&placed.index) {
                    turn.reports.push((placed.index, report));
                }
            }
        }
    }
    for turn in &mut turns {
        // A card still waiting on its answer keeps its group working.
        turn.running |= turn.prose.iter().any(|placed| {
            placed.slot == Slot::Card
                && items[placed.index].borrow().content.status() == Some(ToolStatus::Running)
        });
        turn.describe(items, &presented);
    }
    if let Some(turn) = newest_running.and_then(|at| turns.get_mut(at)) {
        turn.newest_running = true;
    }
    // The agent is at the newest group's work while it still takes steps:
    // it has said nothing since them but pictures, nor asked the reader
    // anything.
    if presented.working()
        && state == Open::Taking
        && let Some(turn) = turns.last_mut()
        && !said(turn, items)
        && !turn.steps.is_empty()
    {
        turn.live = true;
    }
    fold_exchanges(&mut turns, items, &presented);
    turns
}

/// Folds each finished exchange that a later message follows: the work
/// between its prompt and the agent's answer goes under one line counting it.
///
/// An exchange is a group the reader's own message opened and the groups
/// after it, up to the next such group. A message that steered the work, as
/// the daemon placed it, begins no exchange: it is part of the one it
/// steered, and stays in view while the work around it folds. An exchange
/// folds only once the next message exists, which is when the reader has
/// moved on from it, and only when there is more than a single row to fold:
/// a group's line alone already says as much as the fold's would. Work still
/// under way never folds, nor work waiting on the background, nor work
/// holding the row of a helper still at it, which is where the reader sees
/// how that helper stands; nor, while the agent works, the newest exchange
/// before its work that has not answered. An exchange already folded stays
/// so when the agent goes back to work, unless that work is its own. What
/// other agents send, such as a helper's report, opens a group but not an
/// exchange: the agent goes on with the work it is part of, which folds with
/// it up to the answer; what came after the answer stays in view. So does
/// what the agent had answered the reader before any of that set it to work
/// again: the last words may only say that nothing changed since.
///
/// This says what each exchange's state should be; one the reader has in
/// view keeps the state it had, see [`super::Runtime::keep_folds_in_view`].
fn fold_exchanges<'c, T: Borrow<Item>>(
    turns: &mut [Turn],
    items: &[T],
    presented: &impl Presented<'c>,
) {
    // The groups the reader's own message opened.
    let asked: Vec<bool> = turns
        .iter()
        .map(|turn| {
            turn.prompt.iter().any(|&index| {
                let item = items[index].borrow();
                item.role == Role::User && !matches!(item.content, ItemContent::Delivery { .. })
            })
        })
        .collect();
    // The first loaded message opens an exchange whatever it did, as the one
    // that began its turn is not loaded.
    let mut heads: Vec<usize> = Vec::new();
    for at in (0..turns.len()).filter(|&at| asked[at]) {
        if heads.is_empty() || !steers(&turns[at], items) {
            heads.push(at);
        }
    }
    for (opened, pair) in heads.windows(2).enumerate() {
        let exchange = &turns[pair[0]..pair[1]];
        let key = fold_key(&exchange[0].key);
        if exchange.iter().any(|turn| {
            turn.running
                || turn.live
                || turn.outcome == Some(ToolStatus::Waiting)
                || turn
                    .helpers
                    .iter()
                    .any(|agent| presented.helper(agent).is_some_and(at_work))
        }) {
            continue;
        }
        let steered = exchange.iter().rposition(|turn| steers(turn, items));
        let steered = steered.unwrap_or(0);
        let (answering, shown) = answer_of(exchange, steered, items);
        let first = first_answer(&exchange[..answering], steered, items);
        // The answer, where the agent gave one, as against what the harness
        // said at the end.
        let answer = shown
            .and_then(|shown| exchange[answering].prose.get(shown))
            .filter(|placed| placed.slot == Slot::Prose);
        // Nor, while the agent works, does the newest exchange fold with no
        // answer yet: the message after it may have reached that work, as
        // one sent from a client that could not say so or before the daemon
        // restarted would, unmarked. One the harness said had ended, as with
        // a stop, is over, and so is one that had folded before: what set
        // the agent to work again without the reader, such as a helper's
        // report, does not open what they last saw closed.
        let over = shown.is_some_and(|shown| {
            let kept = &exchange[answering].prose[shown..];
            kept.iter().any(|placed| placed.slot != Slot::Thinking)
        });
        if !over && opened + 2 == heads.len() && presented.working() && !presented.settled(&key) {
            continue;
        }
        let folded = &exchange[..=answering];
        // Where what stays in view of a group's prose starts, if any does;
        // the prose before it is work.
        let kept = |at: usize| {
            if at == answering {
                shown
            } else {
                first
                    .filter(|&(group, _)| group == at)
                    .map(|(_, from)| from)
            }
        };
        let worked_prose = |at: usize, turn: &Turn| kept(at).unwrap_or(turn.prose.len());
        let folded_rows: usize = folded
            .iter()
            .enumerate()
            .map(|(at, turn)| {
                // What another agent sent folds with the work it is part of.
                let delivered = if asked[pair[0] + at] {
                    0
                } else {
                    turn.prompt.len()
                };
                delivered + usize::from(!turn.steps.is_empty()) + worked_prose(at, turn)
            })
            .sum();
        if folded_rows < 2 {
            continue;
        }
        // The cards among the prose that started or messaged other agents,
        // which are work too.
        let cards: Vec<Placed> = folded
            .iter()
            .enumerate()
            .flat_map(|(at, turn)| {
                turn.prose[..worked_prose(at, turn)]
                    .iter()
                    .filter(|placed| placed.slot == Slot::Card)
                    .copied()
            })
            .collect();
        // The steps counted by kind, with those cards.
        let work: Vec<Placed> = folded
            .iter()
            .flat_map(Turn::work)
            .chain(&cards)
            .copied()
            .collect();
        // A card says how it went itself, so its group's strip leaves it
        // out; folded, it says so through the line, which hides no failure.
        let (cards_failed, cards_denied) = cards
            .iter()
            .map(|placed| card_setback(items[placed.index].borrow(), presented))
            .fold((0, 0), |(failed, denied), outcome| match outcome {
                Some(ToolStatus::Failed) => (failed + 1, denied),
                Some(ToolStatus::Denied) => (failed, denied + 1),
                _ => (failed, denied),
            });
        let failed = cards_failed + folded.iter().map(|turn| turn.failed).sum::<usize>();
        let denied = cards_denied + folded.iter().map(|turn| turn.denied).sum::<usize>();
        // How the work ended where it did not simply finish: stopped, or
        // ended without a word on how.
        let outcome = folded
            .iter()
            .rev()
            .find_map(|turn| turn.outcome)
            .filter(|outcome| matches!(outcome, ToolStatus::Stopped | ToolStatus::Ended));
        let line = FoldLine {
            worked: time_worked(folded, answer, items),
            summary: match work.as_slice() {
                [] => String::new(),
                steps => summarize_steps(steps, items, presented, failed + denied > 0, false)
                    .unwrap_or_else(|| match steps.len() {
                        1 => "1 step".to_owned(),
                        count => format!("{count} steps"),
                    }),
            },
            steps: work.len(),
            failed,
            denied,
            outcome,
        };
        let mut line = Some(line);
        for (at, turn) in turns[pair[0]..=pair[0] + answering].iter_mut().enumerate() {
            turn.fold = Some(Fold {
                key: key.clone(),
                line: line.take(),
                asked: asked[pair[0] + at],
                answer: kept(at),
            });
        }
    }
}

/// How long the agent worked on `folded`, an exchange's groups up to its
/// `answer`: from the prompt to the answer, or to the last of the work where
/// there is none, less each wait between the agent ending a turn and
/// something else, such as a background command ending, setting it to work
/// again. `None` where a stamp that takes is missing, rather than a time that
/// counts a wait as work or leaves work out.
fn time_worked<T: Borrow<Item>>(
    folded: &[Turn],
    answer: Option<&Placed>,
    items: &[T],
) -> Option<u64> {
    let span = |placed: &Placed| Span::of(items[placed.index].borrow());
    let mut began = folded.first()?.span.start?;
    let mut worked = 0;
    let mut stretch = folded;
    for (at, turn) in folded[..folded.len() - 1].iter().enumerate() {
        if !turn.handed_back {
            continue;
        }
        // Its words end the turn, not its span: a command it left running
        // is stamped when it finishes, which can be what ended the wait.
        let Some(words) = turn.prose.iter().rfind(|placed| placed.slot == Slot::Prose) else {
            continue;
        };
        let ended = span(words).end?;
        worked += ended.saturating_sub(began);
        // What was queued for the agent can be older than its last words.
        began = turn.resumed_at?.max(ended);
        stretch = &folded[at + 1..];
    }
    let ended = match answer {
        Some(answer) => span(answer).start,
        None => stretch.iter().filter_map(|turn| turn.span.end).max(),
    }?;
    Some(worked + ended.saturating_sub(began))
}

/// Whether a helper may still be at work, as far as anything here knows:
/// working, waiting on its own background work or asking; or known only from
/// its provider's listing, which last saw it running. Its exchange does not
/// fold while it is, so that its row, which says how it stands, stays in
/// view rather than going under a line that reads as finished.
pub(super) fn at_work(helper: &chat::Subagent) -> bool {
    helper.is_live() || helper.last_seen_running()
}

/// How a card under a fold went, where its row would say it went wrong:
/// its call failed or was refused, or the helper a launch started failed.
fn card_setback<'c>(item: &Item, presented: &impl Presented<'c>) -> Option<ToolStatus> {
    let status = item.content.status().map(|reported| {
        presented
            .coordinated(item)
            .map_or(reported, |card| card.status(reported))
    });
    match status {
        Some(status @ (ToolStatus::Failed | ToolStatus::Denied)) => Some(status),
        _ => presented
            .launches(item)
            .and_then(|agent| presented.helper(agent))
            .filter(|helper| helper.phase() == chat::SubagentPhase::Failed)
            .map(|_| ToolStatus::Failed),
    }
}

/// Whether the reader's message that opens `turn` reached work already under
/// way, as the daemon placed it when it arrived, rather than beginning a
/// turn. Every part of it says so, but for an image from a daemon that could
/// not place one, which its words then speak for.
fn steers<T: Borrow<Item>>(turn: &Turn, items: &[T]) -> bool {
    let sent = || {
        turn.prompt
            .iter()
            .map(|&index| items[index].borrow())
            .filter(|item| item.reader_message())
    };
    let words = |item: &&Item| matches!(item.content, ItemContent::Text { .. });
    if sent().any(|item| words(&item)) {
        sent().filter(words).all(Item::steered)
    } else {
        sent().next().is_some() && sent().all(Item::steered)
    }
}

/// Which of an exchange's groups holds the agent's answer, and where among
/// its prose what stays in view from it starts; the groups after it, if
/// any, stay in view whole.
///
/// The answer is the agent's last words to the reader: the prose of the
/// last group that has any, from its first words. What came after them,
/// such as one more command, or a helper's report and the work it led to,
/// stays in view, so the fold never takes the answer with it; the line's
/// time runs to those words, as the work it counts ends there. Without any
/// words, as where the reader stopped the work before it said anything, the
/// thought it ended on stays, and what the harness said at the end, such as
/// that the turn was stopped. Words said before `steered`, the group of the
/// last message that steered the exchange, answer nothing: the agent was
/// still at work, and the steer often overruled them.
fn answer_of<T: Borrow<Item>>(
    exchange: &[Turn],
    steered: usize,
    items: &[T],
) -> (usize, Option<usize>) {
    let mut since = exchange.iter().enumerate().skip(steered).rev();
    let answered = since.find_map(|(at, turn)| {
        let answer = turn
            .prose
            .iter()
            .position(|placed| placed.slot == Slot::Prose)?;
        Some((at, Some(answer)))
    });
    if let Some(answered) = answered {
        return answered;
    }
    let last = exchange.len() - 1;
    let prose = &exchange[last].prose;
    let ending = prose
        .iter()
        .rev()
        .take_while(|placed| {
            placed.slot == Slot::Thinking || items[placed.index].borrow().role == Role::System
        })
        .count();
    (last, (ending > 0).then(|| prose.len() - ending))
}

/// Which of `before`, an exchange's groups before the one holding its last
/// words, holds what the agent said as it ended the turn the reader began,
/// and where among its prose that starts.
///
/// Something else, such as a background command ending, then set the agent to
/// work again. Nothing says whether its last words replace that answer or
/// only report on what it was still waiting for, so both stay in view, in
/// their order. What it said as later such turns ended folds, as there can
/// be dozens. Where the reader's own turn ended on anything but words, such
/// as a message to another agent, none of its words are known to be the
/// answer, and those of a later turn never stand in for it. Words before
/// `steered` answer nothing, as in [`answer_of`].
fn first_answer<T: Borrow<Item>>(
    before: &[Turn],
    steered: usize,
    items: &[T],
) -> Option<(usize, usize)> {
    let resumed = |turn: &Turn| {
        turn.prompt
            .iter()
            .any(|&index| matches!(items[index].borrow().content, ItemContent::Delivery { .. }))
    };
    let (at, turn) = before
        .iter()
        .enumerate()
        .skip(steered)
        .take_while(|(at, turn)| *at == steered || !resumed(turn))
        .find(|(_, turn)| turn.handed_back)?;
    let from = turn
        .prose
        .iter()
        .position(|placed| placed.slot == Slot::Prose)?;
    Some((at, from))
}

/// Streaming prose changes its body without changing placement or a group's
/// status/timing. Immutable unchanged items take a pointer comparison; changed
/// steps and timestamps conservatively request normal grouping.
pub(super) fn same_structure(
    previous: &[std::sync::Arc<Item>],
    next: &[std::sync::Arc<Item>],
) -> bool {
    previous.len() == next.len() && previous.iter().zip(next).all(|(old, new)| {
        std::sync::Arc::ptr_eq(old, new) || (
            old.id == new.id && old.role == new.role && old.at == new.at && old.started_at == new.started_at
            && (matches!((&old.content, &new.content),
                (ItemContent::Text { thinking: a, phase: ap, .. }, ItemContent::Text { thinking: b, phase: bp, .. })
                if a == b && ap == bp && renders(&old.content) == renders(&new.content))
                || old.content == new.content))
    })
}

/// Whether an item would put anything on screen.
///
/// A provider that announces a session emits a notice with no body, and the
/// surface used to draw it as an empty rectangle at the top of every
/// conversation - two of them, in fact, one captioned and one blank. A text
/// answer with nothing in it is also the transient state of a message that is
/// about to stream. Reasoning with nothing to read, which is most of what
/// Claude sends, is working time rather than a row: grouping counts its
/// time without placing it.
pub(super) fn renders(content: &ItemContent) -> bool {
    match content {
        ItemContent::Text { thinking: true, .. } => !super::reasoning::contentless(content),
        ItemContent::Text { text, .. } => !text.trim().is_empty(),
        _ => true,
    }
}

/// What grouping reads from items' presentations: what an item did to work
/// with other agents, and what a plain tool call's row says it did. Both
/// are formed once per change to an item and kept with its presentation.
///
/// A closure over coordination alone is one, with no titles kept: a group
/// that is a single tool call then reads that call's input to name itself.
pub(super) trait Presented<'c> {
    fn coordinated(&self, item: &Item) -> Option<&'c Coordinated>;
    fn titled(&self, _item: &Item) -> Option<&'c Title> {
        None
    }
    /// What a shell command did, read once per change to it.
    fn reading(&self, _item: &Item) -> Option<&'c Reading> {
        None
    }
    /// A shell command's line, read from its kept reading or, before one
    /// is formed, from the command itself.
    fn read_command(&self, item: &Item) -> Option<Said> {
        let ItemContent::Command {
            action: chat::CommandAction::Run,
            command,
            status,
            ..
        } = &item.content
        else {
            return None;
        };
        // A command not yet known is told by its title; see `step_label`.
        if command.trim().is_empty() {
            return None;
        }
        let said =
            |reading: &Reading| command_said(reading, *status, &|path| path.to_owned(), None);
        Some(match self.reading(item) {
            Some(reading) => said(reading),
            None => said(&command_reading::read(command)),
        })
    }
    /// Whether `incoming` opens a group of its own rather than joining the
    /// prompt whose latest typed message is `typed`, which has no activity
    /// yet. Parts of one message still share their prompt.
    fn separates(&self, _typed: &Item, _incoming: &Item) -> bool {
        false
    }
    /// Whether the agent is still at work on the newest of these items, so a
    /// thought with nothing to read at the end is thinking still going on.
    fn working(&self) -> bool {
        false
    }
    /// Whether the agent has finished with these items: it is not at work,
    /// and they end where the conversation does.
    fn at_rest(&self) -> bool {
        !self.working()
    }
    /// Whether the agent is still writing the shell command `item`.
    fn being_written(&self, _item: &Item) -> bool {
        false
    }
    /// Whether the exchange whose fold is stored under `key` was already
    /// folded when the turn under way began.
    fn settled(&self, _key: &str) -> bool {
        false
    }
    /// The agent `item` launched, by the ID its conversation lists it under,
    /// when it is a launch drawn as one agent's row: the row a report from
    /// that agent folds into.
    fn launches(&self, item: &Item) -> Option<&'c str> {
        let step = self.coordinated(item)?.only()?;
        if !step.is_card() || step.reading.cli {
            return None;
        }
        match (&step.reading.kind, step.reading.subagents.as_slice()) {
            (chat::coordination::Kind::Spawn(_), [agent]) => Some(agent.as_str()),
            _ => None,
        }
    }
    /// The ID its conversation lists the agent a provider addresses as
    /// `address` under, where that is another.
    fn listed(&self, _address: &str) -> Option<&'c str> {
        None
    }
    /// The listed agent whose report on its work, or notice that it ended,
    /// `item` delivers, by the ID its conversation lists it under.
    fn reported_by(&self, _item: &Item) -> Option<&'c str> {
        None
    }
    /// The agent a launch started, as [`Self::launches`] names it, as this
    /// conversation lists it now.
    fn helper(&self, _agent: &str) -> Option<&'c chat::Subagent> {
        None
    }
    /// Whether `item` is the agent publishing its plan, which the
    /// inspector already shows, so it draws no row.
    fn publishes_plan(&self, _item: &Item) -> bool {
        false
    }
    /// Whether `item` is the call a request waits for an answer to. The
    /// request's card says all it would, so it draws no row until that is
    /// answered.
    fn asked_about(&self, _item: &Item) -> bool {
        false
    }
    /// The conversation's folder, which paths an edit names relative to it
    /// are read against: see [`edited_file`].
    fn directory(&self) -> Option<&'c std::path::Path> {
        None
    }
}

impl<'c, F: Fn(&Item) -> Option<&'c Coordinated>> Presented<'c> for F {
    fn coordinated(&self, item: &Item) -> Option<&'c Coordinated> {
        self(item)
    }
}

/// Where an item belongs inside its group.
///
/// A session notice is filed with the agent's own narration: it is the
/// harness saying something about the session rather than the agent
/// addressing the reader, so it takes the one recessed line that treatment
/// draws instead of being typeset like an answer. It used to be dropped from
/// the transcript entirely and the newest one pinned above it as a heading,
/// which read as the conversation's subtitle and cost a row on every frame.
pub(super) fn slot_of(item: &Item) -> Slot {
    if item.role == Role::System {
        return Slot::Commentary;
    }
    match &item.content {
        ItemContent::Text { thinking: true, .. } => Slot::Thinking,
        ItemContent::Text {
            phase: Phase::Commentary,
            ..
        } => Slot::Commentary,
        content if content.is_step() => Slot::Step,
        _ => Slot::Prose,
    }
}

// The desktop's names for paths and steps are the shared library's, so the
// phone names a step as its row here does; only the home directory a path
// is shown from is this window's, which may be a device's.
#[cfg(test)]
use crate::chat::step_title::{SUMMARY_LIMIT, step_verb};
pub(super) use crate::chat::step_title::{
    Said, command_said, edited_file, headline, step_label, step_title,
};

/// A path as a step row shows it; see [`crate::chat::step_title::shown_path`].
pub(super) fn shown_path<'a>(path: &'a str, working_directory: &std::path::Path) -> Cow<'a, str> {
    crate::chat::step_title::shown_path(path, working_directory, crate::ui_controls::home_folder())
}

/// A path as a clean absolute path; see [`crate::chat::step_title::full_path`].
pub(super) fn full_path(path: &str, working_directory: &std::path::Path) -> Option<String> {
    crate::chat::step_title::full_path(path, working_directory, crate::ui_controls::home_folder())
}

/// Where a command ran, as its caption shows it, or `None` when it ran in the
/// conversation's own directory; see
/// [`crate::chat::step_title::command_directory`].
pub(super) fn command_directory<'a>(
    working_directory: &'a str,
    conversation_directory: &std::path::Path,
) -> Option<Cow<'a, str>> {
    crate::chat::step_title::command_directory(
        working_directory,
        conversation_directory,
        crate::ui_controls::home_folder(),
    )
}

/// What a provider said a shell command was for, when it said something the
/// command does not already say. The row names the command, so this is the
/// secondary line its detail and accessible name carry.
pub(super) fn command_description(content: &ItemContent) -> Option<&str> {
    match content {
        ItemContent::Command {
            label,
            command,
            action: chat::CommandAction::Run,
            ..
        } => {
            let label = label.trim();
            let command = command.trim();
            (!label.is_empty()
                && !command.is_empty()
                && !description_repeats_command(label, command))
            .then_some(label)
        }
        _ => None,
    }
}

/// Whether `label` merely restates `command` (for example `"Run cargo test"`,
/// ``"Ran `git status`"``, or `"cargo test."`), adding no meaning beyond the
/// row header that already says `"Ran <command>"`.
fn description_repeats_command(label: &str, command: &str) -> bool {
    fn strip_code(text: &str) -> &str {
        text.trim()
            .trim_end_matches('.')
            .trim()
            .trim_matches('`')
            .trim()
    }
    let clean_command = strip_code(command);
    if clean_command.is_empty() {
        return false;
    }
    let clean_label = strip_code(label);
    if clean_label.eq_ignore_ascii_case(clean_command) {
        return true;
    }
    // Strip one leading execution verb ("Run ", "Ran ", "Running ", "Execute ").
    let lower = clean_label.to_ascii_lowercase();
    for prefix in ["run ", "ran ", "running ", "execute ", "executing "] {
        if lower.starts_with(prefix) {
            let rest = strip_code(&clean_label[prefix.len()..]);
            if rest.eq_ignore_ascii_case(clean_command) {
                return true;
            }
        }
    }
    false
}

/// A description the closed row keeps beside a command whose first line is
/// not the whole of it: a heredoc, a script, or a continued line.
#[cfg(test)]
pub(super) fn script_description(content: &ItemContent) -> Option<&str> {
    let ItemContent::Command { command, .. } = content else {
        return None;
    };
    command_description(content).filter(|_| command.trim().contains('\n'))
}

/// The caption over an expanded command: where it ran, when that is
/// somewhere else (see [`command_directory`]), and otherwise what it is.
pub(super) fn command_caption<'a>(
    working_directory: &'a str,
    conversation_directory: &std::path::Path,
) -> Cow<'a, str> {
    command_directory(working_directory, conversation_directory).unwrap_or(Cow::Borrowed("Command"))
}

/// What a group did, told by kind and count the way a reader would tell
/// someone: "Edited 2 files, ran 3 commands, read a file". What changed comes
/// first because it is what a reader scrolling back is looking for; a kind
/// that did not happen is left out. `None` when nothing in the group is a
/// kind this can name, which is when a bare count is the honest summary.
fn summarize_steps<'c, T: Borrow<Item>>(
    steps: &[Placed],
    items: &[T],
    presented: &impl Presented<'c>,
    counts_steps: bool,
    // Every step was refused, so none of them happened: the line says what
    // they tried, "Tried to run 2 commands", and its end says why.
    tried: bool,
) -> Option<String> {
    let said = |done: &'static str, tried_to: &'static str| if tried { tried_to } else { done };
    let mut edited_done = std::collections::BTreeSet::new();
    let mut edited_running = std::collections::BTreeSet::new();
    // Edits are named by the files they changed, which is not how many
    // edits there were: a failed edit retried on the same file is two.
    let (mut edits_done, mut edits_running) = (0usize, 0usize);
    let (mut ran_done, mut ran_running) = (0usize, 0usize);
    let (mut read_done, mut read_running) = (0usize, 0usize);
    let (mut searched_done, mut searched_running) = (0usize, 0usize);
    let (mut listed_done, mut listed_running) = (0usize, 0usize);
    let (mut web_done, mut web_running) = (0usize, 0usize);
    let (mut used_done, mut used_running) = (0usize, 0usize);
    let (mut viewed_done, mut viewed_running) = (0usize, 0usize);
    // An edit whose input is still arriving names no file yet, and a
    // summary that left it out would hide a step that is still working.
    let mut preparing = 0usize;
    let (mut coordinating_done, mut coordinating_running) = (0usize, 0usize);
    // A skill is read, and context is added, rather than a tool used.
    let (mut skills_done, mut skills_running) = (0usize, 0usize);
    let (mut context_done, mut context_running) = (0usize, 0usize);
    for placed in steps {
        let item = items.get(placed.index)?.borrow();
        let running = item.content.status() == Some(ToolStatus::Running);
        if let Some(coordinated) = presented.coordinated(item)
            && coordinated.involves_agents()
        {
            // A command that coordinated several times counts each.
            let count = coordinated
                .steps()
                .iter()
                .filter(|step| step.reading.involves_agents())
                .count();
            if running {
                coordinating_running += count;
            } else {
                coordinating_done += count;
            }
            continue;
        }
        let Some((tally, count)) = step_title::tally(&item.content, presented.reading(item)) else {
            continue;
        };
        let add = |done: &mut usize, active: &mut usize| {
            if running {
                *active += count;
            } else {
                *done += count;
            }
        };
        match tally {
            Tally::Edit => {
                let (edits, edited) = if running {
                    (&mut edits_running, &mut edited_running)
                } else {
                    (&mut edits_done, &mut edited_done)
                };
                *edits += 1;
                if let ItemContent::Changes { changes, .. } = &item.content {
                    edited.extend(changes.iter().map(|change| match presented.directory() {
                        Some(directory) => edited_file(&change.path, directory),
                        None => Cow::Borrowed(change.path.as_str()),
                    }));
                }
            }
            Tally::Preparing => preparing += 1,
            Tally::Run => add(&mut ran_done, &mut ran_running),
            Tally::Read => add(&mut read_done, &mut read_running),
            Tally::Search => add(&mut searched_done, &mut searched_running),
            Tally::List => add(&mut listed_done, &mut listed_running),
            Tally::Web => add(&mut web_done, &mut web_running),
            Tally::Tool => add(&mut used_done, &mut used_running),
            Tally::Skill => add(&mut skills_done, &mut skills_running),
            Tally::Context => add(&mut context_done, &mut context_running),
            Tally::Image => add(&mut viewed_done, &mut viewed_running),
        }
    }
    let counted = |count: usize, one: &str, many: &str| match count {
        1 => format!("a {one}"),
        count => format!("{count} {many}"),
    };
    let numbered = |count: usize, one: &str, many: &str| {
        let unit = if count == 1 { one } else { many };
        format!("{count} {unit}")
    };
    let push_pair = |parts: &mut Vec<String>,
                     done: usize,
                     running: usize,
                     past: &'static str,
                     base: &'static str,
                     present: &'static str,
                     one: &str,
                     many: &str| match (done, running) {
        (0, 0) => {}
        (done, 0) => parts.push(format!("{} {}", said(past, base), counted(done, one, many))),
        (0, running) => parts.push(format!("{present} {}", counted(running, one, many))),
        (done, running) => parts.push(format!(
            "{past} {}, {present} {running}",
            numbered(done, one, many)
        )),
    };
    let mut parts = Vec::new();
    // Where the line goes on to count failed or refused steps, it counts
    // edits too, so "1 failed" is one of the edits it names and not one of
    // the files: "Made 2 edits to a file · 1 failed".
    let push_edits = |parts: &mut Vec<String>,
                      edits: usize,
                      edited: &std::collections::BTreeSet<Cow<'_, str>>,
                      past_make: &'static str,
                      past_edit: &'static str,
                      force_numbered: bool| {
        if counts_steps && edits != edited.len() {
            let edits_label = if !force_numbered && edits == 1 {
                "an edit".to_owned()
            } else {
                numbered(edits, "edit", "edits")
            };
            parts.push(if edited.is_empty() {
                format!("{past_make} {edits_label}")
            } else {
                format!(
                    "{past_make} {edits_label} to {}",
                    counted(edited.len(), "file", "files")
                )
            });
        } else if !edited.is_empty() {
            let files = if force_numbered {
                numbered(edited.len(), "file", "files")
            } else {
                counted(edited.len(), "file", "files")
            };
            parts.push(format!("{past_edit} {files}"));
        }
    };
    match (edits_done > 0, edits_running > 0) {
        (false, false) => {}
        (true, false) => push_edits(
            &mut parts,
            edits_done,
            &edited_done,
            said("made", "make"),
            said("edited", "edit"),
            false,
        ),
        (false, true) => push_edits(
            &mut parts,
            edits_running,
            &edited_running,
            "making",
            "editing",
            false,
        ),
        (true, true) => {
            if !counts_steps && !edited_done.is_empty() && !edited_running.is_empty() {
                parts.push(format!(
                    "edited {}, editing {}",
                    numbered(edited_done.len(), "file", "files"),
                    edited_running.len()
                ));
            } else {
                push_edits(
                    &mut parts,
                    edits_done,
                    &edited_done,
                    said("made", "make"),
                    said("edited", "edit"),
                    true,
                );
                push_edits(
                    &mut parts,
                    edits_running,
                    &edited_running,
                    "making",
                    "editing",
                    false,
                );
            }
        }
    }
    if preparing > 0 {
        parts.push(match preparing {
            1 => "preparing an edit".to_owned(),
            count => format!("preparing {count} edits"),
        });
    }
    push_pair(
        &mut parts,
        ran_done,
        ran_running,
        "ran",
        "run",
        "running",
        "command",
        "commands",
    );
    match (read_done, skills_done, read_running, skills_running) {
        (0, 0, 0, 0) => {}
        (done, 0, running, 0) if done > 0 && running > 0 => parts.push(format!(
            "read {}, reading {running}",
            numbered(done, "file", "files")
        )),
        (0, done, 0, running) if done > 0 && running > 0 => parts.push(format!(
            "read {}, reading {running}",
            numbered(done, "skill", "skills")
        )),
        (rd, sd, rr, sr) => {
            match (rd, sd) {
                (0, 0) => {}
                (read, 0) => parts.push(format!("read {}", counted(read, "file", "files"))),
                (0, skills) => parts.push(format!("read {}", counted(skills, "skill", "skills"))),
                (read, skills) => parts.push(format!(
                    "read {} and {}",
                    counted(read, "file", "files"),
                    counted(skills, "skill", "skills")
                )),
            }
            match (rr, sr) {
                (0, 0) => {}
                (read, 0) => parts.push(format!("reading {}", counted(read, "file", "files"))),
                (0, skills) => {
                    parts.push(format!("reading {}", counted(skills, "skill", "skills")))
                }
                (read, skills) => parts.push(format!(
                    "reading {} and {}",
                    counted(read, "file", "files"),
                    counted(skills, "skill", "skills")
                )),
            }
        }
    }
    match (searched_done, searched_running) {
        (0, 0) => {}
        (done, 0) => {
            let word = said("searched", "search");
            parts.push(match done {
                1 => word.to_owned(),
                count => format!("{word} {count} times"),
            });
        }
        (0, running) => parts.push(match running {
            1 => "searching".to_owned(),
            count => format!("searching {count} times"),
        }),
        (done, running) => {
            let done_part = match done {
                1 => "searched once".to_owned(),
                count => format!("searched {count} times"),
            };
            let run_part = match running {
                1 => "searching".to_owned(),
                count => format!("searching {count}"),
            };
            parts.push(format!("{done_part}, {run_part}"));
        }
    }
    push_pair(
        &mut parts,
        listed_done,
        listed_running,
        "listed",
        "list",
        "listing",
        "directory",
        "directories",
    );
    match (web_done, web_running) {
        (0, 0) => {}
        (done, 0) => {
            let searched = said("searched", "search");
            parts.push(match done {
                1 => format!("{searched} the web"),
                count => format!("{searched} the web {count} times"),
            });
        }
        (0, running) => parts.push(match running {
            1 => "searching the web".to_owned(),
            count => format!("searching the web {count} times"),
        }),
        (done, running) => {
            let done_part = match done {
                1 => "searched the web".to_owned(),
                count => format!("searched the web {count} times"),
            };
            let run_part = match running {
                1 => "searching".to_owned(),
                count => format!("searching {count}"),
            };
            parts.push(format!("{done_part}, {run_part}"));
        }
    }
    push_pair(
        &mut parts,
        used_done,
        used_running,
        "used",
        "use",
        "using",
        "tool",
        "tools",
    );
    push_pair(
        &mut parts,
        viewed_done,
        viewed_running,
        "viewed",
        "view",
        "viewing",
        "image",
        "images",
    );
    match (context_done, context_running) {
        (0, 0) => {}
        (done, 0) => {
            let added = said("added", "add");
            parts.push(match done {
                1 => format!("{added} context"),
                count => format!("{added} context {count} times"),
            });
        }
        (0, running) => parts.push(match running {
            1 => "adding context".to_owned(),
            count => format!("adding context {count} times"),
        }),
        (done, running) => {
            let done_part = match done {
                1 => "added context".to_owned(),
                count => format!("added context {count} times"),
            };
            let run_part = match running {
                1 => "adding".to_owned(),
                count => format!("adding {count}"),
            };
            parts.push(format!("{done_part}, {run_part}"));
        }
    }
    match (coordinating_done, coordinating_running) {
        (0, 0) => {}
        (done, 0) => {
            let worked = said("worked", "work");
            parts.push(match done {
                1 => format!("{worked} with another agent"),
                count => format!("{worked} with other agents {count} times"),
            });
        }
        (0, running) => parts.push(match running {
            1 => "working with another agent".to_owned(),
            count => format!("working with other agents {count} times"),
        }),
        (done, running) => {
            let done_part = match done {
                1 => "worked with another agent".to_owned(),
                count => format!("worked with other agents {count} times"),
            };
            let run_part = match running {
                1 => "working with another".to_owned(),
                count => format!("working with {count}"),
            };
            parts.push(format!("{done_part}, {run_part}"));
        }
    }
    let mut summary = parts.join(", ");
    if tried {
        summary.insert_str(0, "tried to ");
    }
    let first = summary.get(..1)?.to_uppercase();
    summary.replace_range(..1, &first);
    Some(summary)
}

#[cfg(test)]
mod tests;
