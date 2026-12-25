//! After an update, the offer to resume the conversations whose work in
//! flight it stopped.
//!
//! The update records what each conversation had under way and whether it
//! survived (`UpdateJob::in_flight`). A conversation whose turn had simply
//! finished has nothing recorded, so it is never offered. Resuming one holds
//! a message asking its agent to pick up where it left off, which the reader
//! sees in the conversation like any queued message.
use super::*;
use crate::model::TerminalId;
use crate::persistence::{Taken, UpdateResumeStore};
use crate::update::UpdateJob;
use crate::update::in_flight::{InFlight, Outcome, ResumePoint, TaskKind};
use crate::{
    device::DeviceKey,
    terminal_ipc::named::{LimitWaitChange, LimitWaitState},
};

pub(super) mod out_of_usage;

/// The most conversations the offer lists by name; the rest are counted.
const LISTED: usize = 6;

#[derive(Default)]
pub(super) struct State {
    /// What every window has taken off the offer, kept apart from their own
    /// databases because one conversation can show in several windows.
    /// Without it the offer is made in this window alone.
    store: Option<Arc<UpdateResumeStore>>,
    /// What each update stopped, the latest first. An earlier update's stays
    /// on offer when a later one comes to nothing or stops other
    /// conversations; no conversation is in two of them.
    stopped: Vec<Stopped>,
    /// Those asked to resume here, until the shared record says this window
    /// took them first.
    taking: Vec<TerminalId>,
    /// Saved history checks for `stopped`: false until the read returns.
    history_checks: HashMap<TerminalId, bool>,
    /// What is still on offer, in each update's order.
    offers: Vec<Outcome>,
    /// The conversations out of usage that wait for the person, which no
    /// update has to do with.
    waits: out_of_usage::Waits,
}

/// The conversations one update stopped at work, and the shared record of
/// them, which goes by that update's job.
struct Stopped {
    job: String,
    chats: Vec<Outcome>,
    /// The ones no window offers any more, once read.
    handled: Option<Vec<TerminalId>>,
}

impl Stopped {
    fn has(&self, id: TerminalId) -> bool {
        self.chats.iter().any(|outcome| outcome.work.id == id)
    }
}

#[derive(Clone, Debug)]
pub enum Action {
    Loaded(String, Result<Vec<TerminalId>, String>),
    HistoryChecked(String, Vec<(TerminalId, bool)>),
    DispatchChecked(super::chat_ui::Target, u64, Vec<(u64, bool)>),
    /// The shared record's answer to taking conversations off the update's
    /// offer, with the ones among them to resume.
    Taken(String, Vec<Resume>, Result<Taken, String>),
    Show(TerminalId),
    Resume(TerminalId),
    ResumeAll,
    Dismiss,
    DismissUnsure,
    /// The daemon's answer to starting or dismissing those out of usage.
    LimitWaitsChanged(out_of_usage::Answer),
}

/// A conversation to resume once this window has taken it off the offer.
#[derive(Clone, Debug)]
pub struct Resume {
    id: TerminalId,
    prompt: String,
    label: String,
    point: Option<ResumePoint>,
    advanced: bool,
}

/// For each conversation, whether its saved history has moved on past the
/// turn an update interrupted: read here, or by the device's daemon in a
/// device window. One a device couldn't answer for counts as not moved on,
/// so its resume is still offered and sent.
fn advanced(checks: Vec<(crate::chat::Launch, ResumePoint)>) -> Vec<bool> {
    if crate::device::is_remote() {
        return cagents_conversation_history::remote::advanced(checks);
    }
    checks
        .iter()
        .map(|(launch, point)| point.advanced_on_disk(launch))
        .collect()
}

pub(super) fn check_resume_dispatch(
    target: super::chat_ui::Target,
    turn: u64,
    launch: crate::chat::Launch,
    checks: Vec<(u64, ResumePoint)>,
) -> Task<Message> {
    let ids = checks.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    cosmic::task::future(async move {
        let checked = tokio::task::spawn_blocking(move || {
            let (ids, points): (Vec<_>, Vec<_>) = checks.into_iter().unzip();
            let checks = points
                .into_iter()
                .map(|point| (launch.clone(), point))
                .collect();
            ids.into_iter().zip(advanced(checks)).collect()
        })
        .await
        .unwrap_or_else(|_| ids.into_iter().map(|id| (id, false)).collect());
        Message::UpdateResume(Action::DispatchChecked(target, turn, checked))
    })
}

impl State {
    /// The offer as every window records it, in the data directory.
    pub(super) fn shared() -> Self {
        Self {
            store: instance::project_dirs().map(|dirs| {
                Arc::new(UpdateResumeStore::at(
                    dirs.data_dir().join("update-resume.sqlite3"),
                ))
            }),
            ..Self::default()
        }
    }

    fn rebuild(&mut self) {
        self.offers = self
            .stopped
            .iter()
            .filter_map(|stopped| Some((&stopped.chats, stopped.handled.as_ref()?)))
            .flat_map(|(chats, handled)| {
                chats
                    .iter()
                    .filter(move |outcome| !handled.contains(&outcome.work.id))
            })
            .cloned()
            .collect();
    }

    /// Takes `id` off the offer here; the shared record is told apart.
    fn handle(&mut self, id: TerminalId) {
        self.offers.retain(|offered| offered.work.id != id);
        if let Some(handled) = self
            .stopped
            .iter_mut()
            .find(|stopped| stopped.has(id))
            .and_then(|stopped| stopped.handled.as_mut())
            && !handled.contains(&id)
        {
            handled.push(id);
        }
    }

    /// `ids` by the job of the update that stopped them, which the shared
    /// record goes by.
    fn by_job(&self, ids: &[TerminalId]) -> Vec<(String, Vec<TerminalId>)> {
        self.stopped
            .iter()
            .filter_map(|stopped| {
                let ids: Vec<_> = ids.iter().copied().filter(|id| stopped.has(*id)).collect();
                (!ids.is_empty()).then(|| (stopped.job.clone(), ids))
            })
            .collect()
    }
}

/// What the row says was stopped, without saying how the app tracks it.
fn summary(work: &InFlight) -> String {
    let counted = |count: usize, one: &str, many: &str| match count {
        1 => format!("1 {one}"),
        count => format!("{count} {many}"),
    };
    let mut parts = Vec::new();
    if work.turn {
        parts.push("a reply in progress".to_owned());
    }
    let subagents = work
        .tasks
        .iter()
        .filter(|task| task.kind == TaskKind::Subagent)
        .count();
    if subagents > 0 {
        parts.push(counted(subagents, "subagent", "subagents"));
    }
    let background = work.tasks.len() - subagents;
    if background > 0 {
        parts.push(counted(background, "background task", "background tasks"));
    }
    // Past the census's limits, tasks and queued messages are only counted.
    if work.unlisted > 0 {
        parts.push(counted(work.unlisted as usize, "other item", "other items"));
    }
    let stopped = match parts.split_last() {
        None => None,
        Some((last, [])) => Some(format!("Stopped {last}")),
        Some((last, rest)) => Some(format!("Stopped {} and {last}", rest.join(", "))),
    };
    // They were counted while the provider ran, which may have received any
    // of them before it stopped.
    let queued = match work.queued.len() {
        0 => None,
        1 => Some("1 message was still queued".to_owned()),
        count => Some(format!("{count} messages were still queued")),
    };
    match (stopped, queued) {
        (Some(stopped), Some(queued)) => format!("{stopped}; {queued}"),
        (Some(said), None) | (None, Some(said)) => said,
        (None, None) => "Its work in progress stopped".to_owned(),
    }
}

/// The message that asks the agent to pick its work up again. It names what
/// was stopped so the agent can check on each.
fn continue_prompt(work: &InFlight) -> String {
    let mut lines = vec![
        "cagents was updated while you were working, and the update stopped work that was still under way here:".to_owned(),
    ];
    if work.turn {
        lines.push("- your turn in progress".to_owned());
    }
    // The reader sees this message too, so a task is named as the provider
    // named it, never by its identifier; those it left unnamed are counted.
    for kind in [
        TaskKind::Subagent,
        TaskKind::Command,
        TaskKind::Step,
        TaskKind::Unknown,
    ] {
        let (one, many) = match kind {
            TaskKind::Subagent => ("subagent", "subagents"),
            TaskKind::Command => ("background command", "background commands"),
            TaskKind::Step => ("background step", "background steps"),
            TaskKind::Unknown => ("background task", "background tasks"),
        };
        let mut unnamed = 0;
        for task in work.tasks.iter().filter(|task| task.kind == kind) {
            if task.name.trim().is_empty() {
                unnamed += 1;
            } else {
                lines.push(format!("- {one} \"{}\"", task.name.trim()));
            }
        }
        match unnamed {
            0 => {}
            1 => lines.push(format!("- 1 {one}")),
            count => lines.push(format!("- {count} {many}")),
        }
    }
    if work.unlisted > 0 {
        lines.push(format!(
            "- {} more background tasks or queued messages",
            work.unlisted
        ));
    }
    match work.queued.len() {
        0 => {}
        1 => lines.push("- 1 queued message, which you may not have received".to_owned()),
        count => lines.push(format!(
            "- {count} queued messages, some of which you may not have received"
        )),
    }
    lines.push(
        "Check what finished and what didn't, then carry on from where you left off.".to_owned(),
    );
    lines.join("\n")
}

/// What the notice says of the conversations another window had already
/// resumed or dismissed when this one asked.
fn elsewhere_notice(labels: &[String]) -> String {
    match labels {
        [one] => format!("{one} was already resumed or dismissed in another window."),
        [rest @ .., last] => format!(
            "{} and {last} were already resumed or dismissed in another window.",
            rest.join(", ")
        ),
        [] => String::new(),
    }
}

/// What the notice says of the conversations not resumed because whether
/// another window had already resumed them could not be read.
fn unchecked_notice(labels: &[String]) -> String {
    let names = match labels {
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        [] => return String::new(),
    };
    format!(
        "Couldn't check whether another window had already resumed {names}, so nothing was sent. Try again."
    )
}

/// What the notice says of the conversations that could not take the
/// message to resume.
fn refused_notice(labels: &[String]) -> String {
    match labels {
        [one] => format!("{one} can't take a message right now, so it wasn't resumed."),
        [rest @ .., last] => format!(
            "{} and {last} can't take a message right now, so they weren't resumed.",
            rest.join(", ")
        ),
        [] => String::new(),
    }
}

impl Cagents {
    /// Takes the latest update job into the offer once it has ended. What
    /// earlier updates stopped stays on offer, but for the conversations this
    /// one found at work again.
    pub(super) fn offer_update_resume(&mut self, job: &UpdateJob) -> Task<Message> {
        if !job.phase.is_terminal() {
            return Task::none();
        }
        let state = &mut self.update_resume;
        if state.stopped.iter().any(|stopped| stopped.job == job.id) {
            return self.check_update_resume_history();
        }
        for id in job.in_flight.iter().map(|outcome| outcome.work.id) {
            if let Some(earlier) = state.stopped.iter_mut().find(|stopped| stopped.has(id)) {
                earlier.chats.retain(|outcome| outcome.work.id != id);
                state.taking.retain(|taking| *taking != id);
                state.history_checks.remove(&id);
            }
        }
        state.stopped.retain(|stopped| !stopped.chats.is_empty());
        let chats: Vec<_> = job
            .in_flight
            .iter()
            .filter(|outcome| outcome.resumable())
            .cloned()
            .collect();
        if chats.is_empty() {
            state.rebuild();
            return Task::none();
        }
        let store = state.store.clone();
        state.stopped.insert(
            0,
            Stopped {
                job: job.id.clone(),
                chats,
                handled: store.is_none().then(Vec::new),
            },
        );
        state.rebuild();
        let Some(store) = store else {
            return self.check_update_resume_history();
        };
        let id = job.id.clone();
        cosmic::task::future(async move {
            let read = id.clone();
            let result = tokio::task::spawn_blocking(move || {
                store.handled(&read).map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::UpdateResume(Action::Loaded(id, result))
        })
    }

    pub(super) fn update_update_resume(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Loaded(job, result) => {
                let state = &mut self.update_resume;
                // An answer for an update since replaced is for nothing shown.
                let Some(stopped) = state.stopped.iter_mut().find(|known| known.job == job) else {
                    return Task::none();
                };
                let handled = result.unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not read the update resume record");
                    Vec::new()
                });
                // What this window took off while it read stays off.
                let mut merged = stopped.handled.take().unwrap_or_default();
                merged.retain(|id| !handled.contains(id));
                stopped.handled = Some(handled.into_iter().chain(merged).collect());
                state.rebuild();
                self.check_update_resume_history()
            }
            Action::HistoryChecked(job, checked) => {
                let state = &mut self.update_resume;
                let mut continued = Vec::new();
                for (id, advanced) in checked {
                    // Not one a later update has stopped since.
                    if !state
                        .stopped
                        .iter()
                        .any(|stopped| stopped.job == job && stopped.has(id))
                    {
                        continue;
                    }
                    state.history_checks.insert(id, true);
                    if advanced {
                        state.handle(id);
                        continued.push(id);
                    }
                }
                self.take_update_offer(continued, Vec::new())
            }
            Action::DispatchChecked(target, turn, checked) => {
                self.update_resume_dispatch_checked(target, turn, checked)
            }
            Action::Taken(job, resumes, result) => self.update_resume_taken(job, resumes, result),
            Action::Show(id) => {
                let Some((card, channel)) = self.session_card(id) else {
                    return Task::none();
                };
                let selected =
                    channel.map_or_else(Task::none, |channel| self.navigate_to_channel(channel));
                Task::batch([selected, cosmic::task::message(Message::FocusCard(card))])
            }
            Action::Resume(id) => {
                if self.overdue_here().any(|wait| wait.chat == id) {
                    self.change_limit_waits(vec![id], LimitWaitChange::Start)
                } else {
                    self.resume_offered([id])
                }
            }
            Action::ResumeAll => {
                let ids: Vec<_> = self.offered_here().map(|outcome| outcome.work.id).collect();
                let overdue = self.overdue_here().map(|wait| wait.chat).collect();
                Task::batch([
                    self.change_limit_waits(overdue, LimitWaitChange::Start),
                    self.resume_offered(ids),
                ])
            }
            Action::LimitWaitsChanged(answer) => self.limit_waits_changed(answer),
            Action::DismissUnsure => {
                let unsure = self.unsure_here().map(|wait| wait.chat).collect();
                self.change_limit_waits(unsure, LimitWaitChange::Stop)
            }
            Action::Dismiss => {
                // Only what this window showed: another window's conversations
                // stay on offer there.
                let ids: Vec<_> = self.offered_here().map(|outcome| outcome.work.id).collect();
                // These stay stopped, as their own notices then say, also
                // where the update's offer listed them.
                let overdue = self
                    .resting_here(LimitWaitState::Overdue)
                    .map(|wait| wait.chat)
                    .collect();
                for id in &ids {
                    self.update_resume.handle(*id);
                }
                Task::batch([
                    self.change_limit_waits(overdue, LimitWaitChange::Stop),
                    self.take_update_offer(ids, Vec::new()),
                ])
            }
        }
    }

    /// Check exact provider history away from the window thread. A card may
    /// appear after the job, so its first attachment also asks for this read.
    pub(super) fn check_update_resume_history(&mut self) -> Task<Message> {
        let state = &self.update_resume;
        let checks: Vec<_> = state
            .offers
            .iter()
            .filter(|outcome| !state.history_checks.contains_key(&outcome.work.id))
            .filter_map(|outcome| {
                let id = outcome.work.id;
                let point = outcome.resume_point.as_ref()?;
                let (card, _) = self.session_card(id)?;
                let launch = self.update_resume_launch(card)?;
                point
                    .matches_launch(launch)
                    .then(|| (id, point.clone(), launch.clone()))
            })
            .collect();
        if checks.is_empty() {
            return Task::none();
        }
        self.update_resume
            .history_checks
            .extend(checks.iter().map(|(id, _, _)| (*id, false)));
        let ids = checks.iter().map(|(id, _, _)| *id).collect::<Vec<_>>();
        let reads = self
            .update_resume
            .by_job(&ids)
            .into_iter()
            .map(|(job, ids)| {
                let checks = checks
                    .iter()
                    .filter(|(id, _, _)| ids.contains(id))
                    .cloned()
                    .collect();
                Self::read_update_resume_history(job, ids, checks)
            });
        Task::batch(reads)
    }

    fn read_update_resume_history(
        job: String,
        ids: Vec<TerminalId>,
        checks: Vec<(TerminalId, ResumePoint, crate::chat::Launch)>,
    ) -> Task<Message> {
        cosmic::task::future(async move {
            let checked = tokio::task::spawn_blocking(move || {
                let (ids, checks): (Vec<_>, Vec<_>) = checks
                    .into_iter()
                    .map(|(id, point, launch)| (id, (launch, point)))
                    .unzip();
                ids.into_iter().zip(advanced(checks)).collect()
            })
            .await
            .unwrap_or_else(|_| ids.into_iter().map(|id| (id, false)).collect());
            Message::UpdateResume(Action::HistoryChecked(job, checked))
        })
    }

    fn update_resume_launch(&self, card: CardId) -> Option<&crate::chat::Launch> {
        match &self.card_state(card)?.kind {
            CardKind::Chat(session) => Some(&session.launch),
            _ => None,
        }
    }

    /// Resumes each offered conversation in `ids` that can take the message,
    /// once this window is the first to take it off the offer, and says
    /// which could not.
    fn resume_offered(&mut self, ids: impl IntoIterator<Item = TerminalId>) -> Task<Message> {
        let mut resumes = Vec::new();
        let mut refused = Vec::new();
        for id in ids {
            let Some(outcome) = self
                .update_resume
                .offers
                .iter()
                .find(|outcome| outcome.work.id == id)
                .filter(|outcome| self.update_resume_eligible(outcome))
            else {
                continue;
            };
            let Some((card, _)) = self.session_card(id) else {
                continue;
            };
            let label = self.offer_label(outcome);
            // It stays on offer, to resume once it can take a message.
            if !self.chat_takes_resume(card) {
                refused.push(label);
                continue;
            }
            resumes.push(Resume {
                id,
                prompt: continue_prompt(&outcome.work),
                label,
                point: outcome.resume_point.clone(),
                advanced: false,
            });
        }
        if !refused.is_empty() {
            self.status = Some(TransientNotice::warning(
                Raised::Background,
                refused_notice(&refused),
            ));
        }
        if resumes.is_empty() {
            return Task::none();
        }
        let ids = resumes.iter().map(|resume| resume.id).collect::<Vec<_>>();
        // Off the offer at once; sent once the shared record answers, unless
        // the reader writes to the conversation first.
        self.update_resume.taking.extend(ids.iter().copied());
        if self.update_resume.store.is_none() && resumes.iter().all(|resume| resume.point.is_none())
        {
            let mut tasks = Vec::new();
            for (job, first) in self.update_resume.by_job(&ids) {
                let resumes = resumes
                    .iter()
                    .filter(|resume| first.contains(&resume.id))
                    .cloned()
                    .collect();
                let taken = Taken {
                    first,
                    handled: Vec::new(),
                };
                tasks.push(self.update_resume_taken(job, resumes, Ok(taken)));
            }
            return Task::batch(tasks);
        }
        self.take_update_offer(ids, resumes)
    }

    /// Takes `ids` off the offer in every window, then resumes those of
    /// `resumes` this window took first.
    fn take_update_offer(&self, ids: Vec<TerminalId>, resumes: Vec<Resume>) -> Task<Message> {
        Task::batch(
            self.update_resume
                .by_job(&ids)
                .into_iter()
                .map(|(job, ids)| {
                    let resumes = resumes
                        .iter()
                        .filter(|resume| ids.contains(&resume.id))
                        .cloned()
                        .collect();
                    self.take_offer_of(job, ids, resumes)
                }),
        )
    }

    /// [`Self::take_update_offer`] for the conversations the update `job`
    /// stopped.
    fn take_offer_of(
        &self,
        job: String,
        ids: Vec<TerminalId>,
        resumes: Vec<Resume>,
    ) -> Task<Message> {
        let store = self.update_resume.store.clone();
        if store.is_none() && resumes.is_empty() {
            return Task::none();
        }
        let checks: Vec<_> = resumes
            .iter()
            .enumerate()
            .filter_map(|(index, resume)| {
                let point = resume.point.clone()?;
                let (card, _) = self.session_card(resume.id)?;
                Some((index, (self.update_resume_launch(card)?.clone(), point)))
            })
            .collect();
        cosmic::task::future(async move {
            let taking = job.clone();
            let mut checked = resumes.clone();
            let result = tokio::task::spawn_blocking(move || {
                let result = match store {
                    Some(store) => store.take(&taking, &ids).map_err(|error| error.to_string()),
                    None => Ok(Taken {
                        first: ids,
                        handled: Vec::new(),
                    }),
                };
                let (indices, checks): (Vec<_>, Vec<_>) = checks.into_iter().unzip();
                for (index, advanced) in indices.into_iter().zip(advanced(checks)) {
                    checked[index].advanced = advanced;
                }
                (checked, result)
            })
            .await;
            let (resumes, result) =
                result.unwrap_or_else(|error| (resumes, Err(error.to_string())));
            Message::UpdateResume(Action::Taken(job, resumes, result))
        })
    }

    fn update_resume_taken(
        &mut self,
        job: String,
        resumes: Vec<Resume>,
        result: Result<Taken, String>,
    ) -> Task<Message> {
        // An update that began while the record was asked would stop them again.
        let updating = self.update_ui.updating();
        let state = &mut self.update_resume;
        let Some(stopped) = state.stopped.iter_mut().find(|known| known.job == job) else {
            return Task::none();
        };
        // One the reader wrote to while the record was asked is under way
        // again, and no longer being taken. One a later update stopped is
        // that update's to offer.
        let resumes: Vec<_> = resumes
            .into_iter()
            .filter(|resume| state.taking.contains(&resume.id) && stopped.has(resume.id))
            .collect();
        state
            .taking
            .retain(|id| !resumes.iter().any(|resume| resume.id == *id));
        let first = match result {
            Ok(taken) => {
                if let Some(handled) = &mut stopped.handled {
                    for id in taken.handled {
                        if !handled.contains(&id) {
                            handled.push(id);
                        }
                    }
                }
                taken.first
            }
            // Unable to ask the other windows, it resumes none: another may
            // have sent the same message. They stay on offer to try again.
            Err(error) => {
                tracing::warn!(%error, "could not record the update resume offer");
                state.rebuild();
                let labels: Vec<_> = resumes.into_iter().map(|resume| resume.label).collect();
                if !labels.is_empty() {
                    self.status = Some(TransientNotice::warning(
                        Raised::Asked,
                        unchecked_notice(&labels),
                    ));
                }
                return Task::none();
            }
        };
        state.rebuild();
        let mut tasks = Vec::new();
        let mut elsewhere = Vec::new();
        let mut refused = Vec::new();
        for resume in resumes {
            let card = self.session_card(resume.id).map(|(card, _)| card);
            if resume.advanced
                || card
                    .zip(resume.point.as_ref())
                    .is_some_and(|(card, point)| {
                        self.update_resume_launch(card)
                            .is_none_or(|launch| !point.matches_launch(launch))
                            || self.chat_update_resume_advanced(card, point)
                    })
            {
                self.update_resume.handle(resume.id);
                continue;
            }
            if !first.contains(&resume.id) {
                self.update_resume.waits.settled(resume.id);
                elsewhere.push(resume.label);
                continue;
            }
            let sent = card.filter(|_| !updating).and_then(|card| {
                self.resume_lost_work(card, resume.prompt.clone(), resume.point.clone())
            });
            match sent {
                Some(task) => {
                    self.update_resume.handle(resume.id);
                    self.update_resume.waits.settled(resume.id);
                    tasks.push(task);
                }
                None => refused.push(resume),
            }
        }
        if !refused.is_empty() {
            // Changed while the record was asked: back on offer, here and in
            // the other windows.
            let ids: Vec<_> = refused.iter().map(|resume| resume.id).collect();
            let state = &mut self.update_resume;
            if let Some(handled) = state
                .stopped
                .iter_mut()
                .find(|known| known.job == job)
                .and_then(|known| known.handled.as_mut())
            {
                handled.retain(|id| !ids.contains(id));
                state.rebuild();
            }
            let labels: Vec<_> = refused.into_iter().map(|resume| resume.label).collect();
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                refused_notice(&labels),
            ));
            if let Some(store) = self.update_resume.store.clone() {
                tasks.push(
                    iced::Task::future(async move {
                        let restored =
                            tokio::task::spawn_blocking(move || store.restore(&job, &ids))
                                .await
                                .map_err(|error| error.to_string())
                                .and_then(|result| result.map_err(|error| error.to_string()));
                        if let Err(error) = restored {
                            tracing::warn!(%error, "could not put a chat back on offer");
                        }
                    })
                    .discard(),
                );
            }
        } else if !elsewhere.is_empty() {
            self.status = Some(TransientNotice::warning(
                Raised::Asked,
                elsewhere_notice(&elsewhere),
            ));
        }
        Task::batch(tasks)
    }

    /// Takes the conversation in `card` off the offer once the reader writes
    /// to it themselves: it is under way again, and a message about stopped
    /// work would arrive after their own.
    pub(super) fn update_resume_continued(&mut self, card: CardId) -> Task<Message> {
        let Some(CardKind::Chat(session)) = self.card_state(card).map(|state| &state.kind) else {
            return Task::none();
        };
        let id = session.id;
        // A resume still asking the record is not sent after their message,
        // even once another answer has taken the row off the offer.
        let state = &mut self.update_resume;
        let pending = state.taking.contains(&id);
        state.taking.retain(|taking| *taking != id);
        if !pending && !state.offers.iter().any(|outcome| outcome.work.id == id) {
            return Task::none();
        }
        state.handle(id);
        self.take_update_offer(vec![id], Vec::new())
    }

    /// Keep confirmed advancement even if the pane subsequently reads an
    /// older history page or releases its transcript.
    pub(super) fn observe_update_resume_advance(&mut self, card: CardId) -> Task<Message> {
        if self.update_resume.offers.is_empty() {
            return Task::none();
        }
        let Some(CardKind::Chat(session)) = self.card_state(card).map(|state| &state.kind) else {
            return Task::none();
        };
        let id = session.id;
        let advanced = self.update_resume.offers.iter().any(|outcome| {
            outcome.work.id == id
                && outcome
                    .resume_point
                    .as_ref()
                    .is_some_and(|point| self.chat_update_resume_advanced(card, point))
        });
        if !advanced {
            return Task::none();
        }
        self.update_resume.handle(id);
        self.update_resume.taking.retain(|taking| *taking != id);
        self.take_update_offer(vec![id], Vec::new())
    }

    /// The offered conversations this window holds a tab for. Another
    /// window's are offered there. None while an update runs, which would
    /// stop them again; they are offered once it has ended.
    fn offered_here(&self) -> impl Iterator<Item = &Outcome> {
        self.update_resume
            .offers
            .iter()
            .filter(|outcome| self.update_resume_eligible(outcome))
    }

    fn update_resume_eligible(&self, outcome: &Outcome) -> bool {
        let id = outcome.work.id;
        !self.update_ui.updating()
            && !self.update_resume.taking.contains(&id)
            && !self.update_resume.waits.unsure(id)
            && self.update_resume.history_checks.get(&id) != Some(&false)
            && self.session_card(id).is_some_and(|(card, _)| {
                outcome.resume_point.as_ref().is_none_or(|point| {
                    self.update_resume_launch(card)
                        .is_some_and(|launch| point.matches_launch(launch))
                        && !self.chat_update_resume_advanced(card, point)
                })
            })
    }

    /// The title this window shows the conversation by.
    fn session_title(&self, id: TerminalId) -> Option<String> {
        self.session_card(id)
            .and_then(|(card, _)| self.card_state(card))
            .map(|state| self.card_display_title(state).trim().to_owned())
            .filter(|title| !title.is_empty())
    }

    fn offer_label(&self, outcome: &Outcome) -> String {
        self.session_title(outcome.work.id)
            .or_else(|| {
                let label = outcome.label.trim();
                (!label.is_empty()).then(|| label.to_owned())
            })
            .unwrap_or_else(|| "A chat".to_owned())
    }

    pub(super) fn update_resume_banner(&self) -> Element<'_, Message> {
        let cards: Vec<_> = [self.resume_card(), self.look_first_card()]
            .into_iter()
            .flatten()
            .map(|rows| {
                widget::container(widget::column::with_children(rows).spacing(space::XS))
                    .padding(space::M)
                    .width(Length::Fill)
                    .class(cosmic::theme::Container::Dialog(false))
                    .into()
            })
            .collect();
        if cards.is_empty() {
            return iced::widget::Space::new().height(Length::Shrink).into();
        }
        widget::column::with_children(cards)
            .spacing(space::XS)
            .into()
    }

    /// The conversations to resume, by what stopped them, which one press
    /// resumes together.
    fn resume_card(&self) -> Option<Vec<Element<'_, Message>>> {
        let offered: Vec<_> = self.offered_here().collect();
        let overdue: Vec<_> = self.overdue_here().collect();
        let enabled = !self.modal_is_open();
        let all = offered.len() + overdue.len();
        if all == 0 {
            return None;
        }
        let mut buttons: Vec<Element<'_, Message>> = Vec::new();
        if all > 1 {
            buttons.push(
                crate::ui_controls::button::primary("Resume all")
                    .name("Resume every chat listed")
                    .on_press_maybe(enabled.then_some(Message::UpdateResume(Action::ResumeAll)))
                    .into(),
            );
        }
        buttons.push(dismiss(
            "update-resume.dismiss",
            "Dismiss the offer to resume stopped work",
            enabled.then_some(Action::Dismiss),
        ));
        let row = |id, label: String, detail| {
            let resume = if all == 1 {
                crate::ui_controls::button::primary("Resume")
            } else {
                crate::ui_controls::button::secondary("Resume")
            };
            let resume = resume
                .name(format!("Resume {label}"))
                .on_press_maybe(enabled.then_some(Message::UpdateResume(Action::Resume(id))));
            conversation(id, label, detail, enabled, resume)
        };
        let more = |count: usize| {
            design::caption(format!(
                "and {} more; Resume all includes them",
                count - LISTED
            ))
        };
        let mut rows = Vec::new();
        if !offered.is_empty() {
            rows.push(header(
                match offered.len() {
                    1 => "The update stopped work in 1 chat".to_owned(),
                    count => format!("The update stopped work in {count} chats"),
                },
                if offered.len() == 1 {
                    "Resume asks it to check where it got to and carry on."
                } else {
                    "Resume asks each one to check where it got to and carry on."
                },
                std::mem::take(&mut buttons),
            ));
            for outcome in offered.iter().take(LISTED) {
                rows.push(row(
                    outcome.work.id,
                    self.offer_label(outcome),
                    summary(&outcome.work),
                ));
            }
            if offered.len() > LISTED {
                rows.push(more(offered.len()).into());
            }
        }
        if !overdue.is_empty() {
            rows.push(header(
                match overdue.len() {
                    1 => "1 chat has had its usage back for over a day".to_owned(),
                    count => format!("{count} chats have had their usage back for over a day"),
                },
                "After that long, cagents doesn’t continue by itself. Resume asks for the work to be finished.",
                buttons,
            ));
            let calendar = crate::ui_controls::Calendar::now();
            for wait in overdue.iter().take(LISTED) {
                let back = wait
                    .until_ms
                    .and_then(crate::ui_controls::timestamp_ms)
                    .map_or_else(String::new, |back| {
                        format!("Usage came back {}", calendar.recent(back).in_sentence())
                    });
                rows.push(row(wait.chat, self.resting_label(wait.chat), back));
            }
            if overdue.len() > LISTED {
                rows.push(more(overdue.len()).into());
            }
        }
        Some(rows)
    }

    /// The conversations that may have been asked to go on already. Each is
    /// started where its last messages show, never from here.
    fn look_first_card(&self) -> Option<Vec<Element<'_, Message>>> {
        let unsure: Vec<_> = self.unsure_here().collect();
        if unsure.is_empty() {
            return None;
        }
        let enabled = !self.modal_is_open();
        let mut rows = vec![header(
            match unsure.len() {
                1 => "Look at 1 chat before you start it again".to_owned(),
                count => format!("Look at {count} chats before you start them again"),
            },
            if unsure.len() == 1 {
                "It ran out of usage, and cagents can’t tell whether it was already asked to continue."
            } else {
                "They ran out of usage, and cagents can’t tell whether they were already asked to continue."
            },
            vec![dismiss(
                "update-resume.dismiss-unsure",
                "Dismiss the chats to look at",
                enabled.then_some(Action::DismissUnsure),
            )],
        )];
        for wait in unsure.iter().take(LISTED) {
            let label = self.resting_label(wait.chat);
            let show = crate::ui_controls::button::secondary("Show")
                .name(format!("Show {label} to look at its last messages"))
                .on_press_maybe(enabled.then_some(Message::UpdateResume(Action::Show(wait.chat))));
            rows.push(conversation(wait.chat, label, String::new(), enabled, show));
        }
        if unsure.len() > LISTED {
            rows.push(design::caption(format!("and {} more", unsure.len() - LISTED)).into());
        }
        Some(rows)
    }
}

/// What a group of conversations has in common, and what goes for all of it.
fn header<'a>(
    heading: String,
    explained: &'static str,
    buttons: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    let words = widget::column::with_children(vec![
        design::heading(heading).into(),
        design::caption(explained).into(),
    ])
    .spacing(space::XXS)
    .width(Length::Fill);
    widget::row::with_children(std::iter::once(words.into()).chain(buttons))
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into()
}

fn dismiss<'a>(
    id: &'static str,
    name: &'static str,
    action: Option<Action>,
) -> Element<'a, Message> {
    crate::ui_controls::icon_button(Icon::Close, "Dismiss")
        .id(widget::Id::new(id))
        .name(name)
        .on_press_maybe(action.map(Message::UpdateResume))
        .into()
}

/// A conversation by its title, which shows it, with `detail` and `button`.
fn conversation<'a>(
    id: TerminalId,
    label: String,
    detail: String,
    enabled: bool,
    button: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    let name = format!("Show {label}");
    widget::row::with_children(vec![
        crate::ui_controls::button::quiet(label)
            .name(name)
            .on_press_maybe(enabled.then_some(Message::UpdateResume(Action::Show(id))))
            .into(),
        design::caption(detail).width(Length::Fill).into(),
        button.into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center)
    .into()
}

#[cfg(test)]
mod tests;
