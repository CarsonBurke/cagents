//! The changes and commits a device's checkouts hold, which their rows in the
//! sidebar show as a local window's do.

use super::*;
use crate::{
    repository::RepositoryRequest,
    revision::{Revisioned, SharedRevisioned},
};

/// A project's checkouts rest this many times as long as the device took to
/// read them, so a large repository doesn't keep the device busy.
const REST: u32 = 20;

/// How many checkouts one read asks for. More are read in parts, one after
/// another, as a read is answered only once it has them all. A large
/// repository's checkouts take a device about half a second each, four at a
/// time, so the first rows wait some two seconds rather than minutes, and a
/// search that changes leaves no more than this to be read for nothing.
const PART: usize = 16;

/// After this many parts in a row that told of no checkout, the others wait.
/// One alone may be of checkouts that can't be read, such as deleted ones.
const SILENT_PARTS: u32 = 2;

/// How long a device that predates the request isn't asked again, unless
/// someone refreshes a project or the device's daemon restarts.
const OUTDATED_FOR: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
pub(super) struct State {
    projects: HashMap<ProjectId, Read>,
    /// The checkouts a project's reads asked for and weren't told about. The
    /// next begins with them, so no checkout of a large project is always
    /// left out.
    left_out: HashMap<ProjectId, HashSet<PathBuf>>,
    /// The checkouts known to have changed since they were last told about,
    /// and those a read of their project passed over as nothing shows them.
    /// They are read while the rest of their project rests, once something
    /// shows them. Those the parts of a read have yet to get to are too.
    owed: Revisioned<HashMap<ProjectId, HashMap<PathBuf, Due>>>,
    /// The checkouts whose files Git is still writing, which would look mostly
    /// deleted. They are read once a listing says that it is done, or when
    /// someone asks: a `git worktree add` that was cut short never is. Each
    /// is `true` from then until it is told about, however long that takes.
    unwritten: HashMap<ProjectId, HashMap<PathBuf, bool>>,
    /// The projects whose last read told of no checkout.
    silent: HashMap<ProjectId, Silent>,
    /// The run of the device's daemon that the window last reached.
    run: Option<crate::model::DaemonRun>,
    outdated: Option<Instant>,
    /// Set while someone types a search. What came into view isn't read until
    /// the typing pauses. A listing meanwhile can still start a read.
    typing: Option<iced::task::Handle>,
    /// The rows last found to show nothing owed.
    looked: Option<Rows>,
}

/// When a checkout that is owed is read, provided that something shows it.
/// Those due first come first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Due {
    AtOnce,
    /// With the project's next listing, as the device failed to answer.
    Listed,
    /// Not before this time, as a read of it went unanswered.
    After(Instant),
}

/// A device that answers for none of a project's checkouts. After
/// [`SILENT_PARTS`] it is asked for one more part at a time, each after a longer
/// wait, until it tells of a checkout. Each is of those not asked for yet, then
/// of those asked for longest ago, so that first rows that can't be read don't
/// hold up the others. A Refresh asks for the first rows.
#[derive(Clone, Copy)]
struct Silent {
    parts: u32,
    /// When to ask for the next part, with a listing of the project.
    until: Instant,
}

impl Silent {
    fn waits(self) -> bool {
        self.parts >= SILENT_PARTS
    }
}

/// What the rows on screen follow from, and whether one shows a checkout to
/// read: while it is the same, so is the answer.
#[derive(PartialEq)]
struct Rows {
    list: u64,
    projects: u64,
    owed: u64,
    compact: bool,
    pane: bool,
    owing: Vec<ProjectId>,
}

enum Read {
    /// Asked for at this time, and not answered yet. `stale` is set when
    /// [`State::wake`] arrives while this read is in flight, so its completion
    /// skips resting and triggers an immediate reread.
    Asked {
        at: Instant,
        stale: bool,
        /// How many checkouts it asked for.
        checkouts: u32,
        /// Those of them that were owed, until they are told about.
        owed: HashSet<PathBuf>,
        /// All of them, to ask for again if the device fails to answer.
        reading: Vec<PathBuf>,
        /// Set for a read of owed checkouts alone: the time the project rests
        /// until, which it leaves as it was unless it took long itself.
        rests: Option<Instant>,
        /// Set for one of the parts of a read. The project rests for them all.
        part: bool,
        /// Whether it left checkouts to the next part.
        more: bool,
        /// Those of them that an earlier read asked for in vain.
        unanswered: HashSet<PathBuf>,
        /// Whether it only asks again for such, beside the project's rest.
        retry: bool,
        answer: Answer,
    },
    /// Not asked for again before `until`, but for the checkouts owed.
    Rests {
        until: Instant,
        /// Whether the last read left checkouts to another part.
        more: bool,
    },
}

/// What a read has told about.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Answer {
    Nothing,
    Checkouts,
    /// One that an earlier read asked for in vain.
    Unanswered,
}

impl State {
    /// Drops what a project that left the window was asked for.
    pub(super) fn forget(&mut self, project_id: ProjectId) {
        self.projects.remove(&project_id);
        self.left_out.remove(&project_id);
        self.owed.remove(&project_id);
        self.unwritten.remove(&project_id);
        self.silent.remove(&project_id);
    }

    /// Ends a project's rest, or marks an in-flight read stale so a fresh read
    /// follows when it finishes, since what any of its checkouts holds may
    /// have changed. [`Self::owe`] is for a change to known checkouts.
    pub(super) fn wake(&mut self, project_id: ProjectId) {
        match self.projects.get_mut(&project_id) {
            Some(Read::Rests { .. }) => {
                self.projects.remove(&project_id);
            }
            Some(Read::Asked { stale, .. }) => {
                *stale = true;
            }
            None => {}
        }
    }

    /// Has `checkouts` read without waiting for the project's rest to end,
    /// or again after a read in flight, which may have missed their change.
    /// The project's other checkouts go on resting: in one with a thousand,
    /// some checkout changes branch every few minutes.
    pub(super) fn owe(
        &mut self,
        project_id: ProjectId,
        checkouts: impl IntoIterator<Item = PathBuf>,
    ) {
        let mut checkouts = checkouts.into_iter().peekable();
        if checkouts.peek().is_some() {
            self.owed
                .entry(project_id)
                .or_default()
                .extend(checkouts.map(|checkout| (checkout, Due::AtOnce)));
        }
    }

    /// Takes in a project's listing: the checkouts that appeared in it or
    /// `changed` branch, and those Git has `unwritten` files for.
    pub(super) fn listed(
        &mut self,
        project_id: ProjectId,
        changed: Vec<PathBuf>,
        unwritten: HashSet<PathBuf>,
    ) {
        let mut before = self.unwritten.remove(&project_id).unwrap_or_default();
        let unwritten: HashMap<_, _> = unwritten
            .into_iter()
            .map(|checkout| {
                let asked = before.remove(&checkout).unwrap_or(false);
                (checkout, asked)
            })
            .collect();
        self.owe(
            project_id,
            changed
                .into_iter()
                .chain(before.into_keys())
                .filter(|checkout| !unwritten.contains_key(checkout)),
        );
        if !unwritten.is_empty() {
            self.unwritten.insert(project_id, unwritten);
        }
        if let Some(owed) = self.owed.get_mut(&project_id) {
            for due in owed.values_mut().filter(|due| **due == Due::Listed) {
                *due = Due::AtOnce;
            }
        }
    }

    /// Has the checkouts Git is still writing read too, as someone asked:
    /// now or, if a read is running or nothing shows them, once that changes.
    fn ask_for_unwritten(&mut self, project_id: ProjectId) {
        let Some(unwritten) = self.unwritten.get_mut(&project_id) else {
            return;
        };
        let newly = unwritten
            .iter_mut()
            .filter_map(|(checkout, asked)| {
                (!std::mem::replace(asked, true)).then(|| checkout.clone())
            })
            .collect::<Vec<_>>();
        self.owe(project_id, newly);
    }

    /// Which of the `shown` checkouts to read now, and remembers that they
    /// are; none while the project waits. No more than a [`PART`] are, the
    /// first ones, and the others are owed. The `hidden` ones are owed until
    /// something shows them. `asked` is a read someone asked for, which
    /// doesn't wait.
    fn starts(
        &mut self,
        project_id: ProjectId,
        mut shown: Vec<PathBuf>,
        mut hidden: Vec<PathBuf>,
        asked: bool,
        now: Instant,
    ) -> Vec<PathBuf> {
        if asked {
            self.ask_for_unwritten(project_id);
        }
        let outdated = !asked
            && self
                .outdated
                .is_some_and(|at| now.saturating_duration_since(at) < OUTDATED_FOR);
        let (rests, continues) = match self.projects.get_mut(&project_id) {
            Some(Read::Asked { stale, rests, .. }) => {
                // One of owed checkouts alone isn't the read asked for.
                *stale |= asked && rests.is_some();
                return Vec::new();
            }
            Some(&mut Read::Rests { until, more }) if !asked && now < until => (Some(until), more),
            Some(Read::Rests { .. }) | None => (None, false),
        };
        if outdated {
            return Vec::new();
        }
        if let Some(unwritten) = self.unwritten.get(&project_id) {
            let readable = |checkout: &PathBuf| unwritten.get(checkout) != Some(&false);
            shown.retain(readable);
            hidden.retain(readable);
        }
        let silent = self
            .silent
            .get(&project_id)
            .copied()
            .filter(|silent| silent.waits());
        let mut checkouts = shown;
        // Those that have since gone are owed no longer.
        let mut before = self.owed.remove(&project_id).unwrap_or_default();
        let mut later = HashMap::new();
        if rests.is_some() {
            checkouts.retain(|checkout| match before.get(checkout) {
                Some(&Due::After(due)) if now < silent.map_or(due, |silent| silent.until) => {
                    later.insert(checkout.clone(), Due::After(due));
                    false
                }
                Some(Due::Listed) => {
                    later.insert(checkout.clone(), Due::Listed);
                    false
                }
                Some(_) => true,
                None => false,
            });
            later.extend(
                hidden
                    .iter()
                    .filter_map(|checkout| before.remove_entry(checkout)),
            );
        } else {
            later.extend(hidden.into_iter().map(|checkout| (checkout, Due::AtOnce)));
        }
        // Those that went unanswered don't hold up the ones not yet asked for.
        if rests.is_some() || silent.is_some() && !asked {
            checkouts.sort_by_key(|checkout| before.get(checkout).copied());
        }
        let left = checkouts
            .split_off(PART.min(checkouts.len()))
            .into_iter()
            .map(|checkout| {
                let due = match before.get(&checkout) {
                    Some(&due) if rests.is_some() => due,
                    Some(&due @ Due::After(_)) if silent.is_some() => due,
                    _ => Due::AtOnce,
                };
                (checkout, due)
            })
            .collect::<Vec<_>>();
        // Those that went unanswered don't have another part follow at once.
        let more = left.iter().any(|(_, due)| *due == Due::AtOnce);
        later.extend(left);
        if !later.is_empty() {
            self.owed.insert(project_id, later);
        }
        if checkouts.is_empty() {
            return checkouts;
        }
        let owed = checkouts
            .iter()
            .filter(|checkout| before.contains_key(*checkout))
            .cloned()
            .collect();
        let retry = rests.is_some()
            && checkouts
                .iter()
                .all(|checkout| matches!(before.get(checkout), Some(Due::After(_))));
        let left_out = self.left_out.entry(project_id).or_default();
        let unanswered = checkouts
            .iter()
            .filter(|checkout| left_out.contains(*checkout))
            .cloned()
            .collect();
        // The device goes through them in order until its time is up. Behind
        // some that hang, one that changed could be left out each time.
        checkouts.sort_by_key(|checkout| {
            (
                before.get(checkout) != Some(&Due::AtOnce),
                !left_out.contains(checkout),
            )
        });
        if rests.is_none() {
            let owed = self.owed.get(&project_id);
            left_out.retain(|checkout| owed.is_some_and(|owed| owed.contains_key(checkout)));
        }
        left_out.extend(checkouts.iter().cloned());
        self.projects.insert(
            project_id,
            Read::Asked {
                at: now,
                stale: false,
                checkouts: checkouts.len().try_into().unwrap_or(u32::MAX),
                owed,
                reading: checkouts.clone(),
                rests,
                part: more || continues,
                more,
                unanswered,
                retry,
                answer: Answer::Nothing,
            },
        );
        checkouts
    }

    /// Whether something showing `checkouts` has one of them read: one owed
    /// that no read has asked for yet. One that went unanswered waits for the
    /// project's next listing, so that a device out of reach isn't asked over
    /// and over.
    fn owes_any<'a>(
        &self,
        project_id: ProjectId,
        checkouts: impl IntoIterator<Item = &'a Path>,
    ) -> bool {
        self.owed.get(&project_id).is_some_and(|owed| {
            checkouts
                .into_iter()
                .any(|checkout| owed.get(checkout) == Some(&Due::AtOnce))
        })
    }

    /// The projects with checkouts to read once something shows them.
    fn owing(&self, now: Instant) -> Vec<ProjectId> {
        if self
            .outdated
            .is_some_and(|at| now.saturating_duration_since(at) < OUTDATED_FOR)
        {
            return Vec::new();
        }
        self.owed
            .iter()
            .filter(|(project_id, owed)| {
                !matches!(self.projects.get(project_id), Some(Read::Asked { .. }))
                    && owed.values().any(|due| *due == Due::AtOnce)
            })
            .map(|(project_id, _)| *project_id)
            .collect()
    }

    /// Notes that a project's read told of `checkout`.
    fn told(&mut self, project_id: ProjectId, checkout: &Path) {
        if let Some(left_out) = self.left_out.get_mut(&project_id) {
            left_out.remove(checkout);
        }
        if let Some(Read::Asked {
            owed,
            unanswered,
            answer,
            ..
        }) = self.projects.get_mut(&project_id)
        {
            owed.remove(checkout);
            *answer = (*answer).max(if unanswered.contains(checkout) {
                Answer::Unanswered
            } else {
                Answer::Checkouts
            });
        }
        if let Some(asked) = self
            .unwritten
            .get_mut(&project_id)
            .and_then(|unwritten| unwritten.get_mut(checkout))
        {
            *asked = false;
        }
    }

    /// Has what the read in flight asked for wait for the project's next
    /// listing, as the read failed, and the `shown` checkouts that are owed
    /// with it: another part would fail too.
    fn failed(&mut self, project_id: ProjectId, shown: &[PathBuf]) {
        let Some(Read::Asked { reading, .. }) = self.projects.get_mut(&project_id) else {
            return;
        };
        let owed = self.owed.entry(project_id).or_default();
        for checkout in std::mem::take(reading) {
            owed.entry(checkout).or_insert(Due::Listed);
        }
        for checkout in shown {
            if let Some(due) = owed.get_mut(checkout)
                && *due == Due::AtOnce
            {
                *due = Due::Listed;
            }
        }
    }

    /// Whether the device told of no checkout in so many parts that the others
    /// wait until it tells of one.
    fn waits_for_answer(&self, project_id: ProjectId) -> bool {
        self.silent
            .get(&project_id)
            .is_some_and(|silent| silent.waits())
    }

    /// Has the `shown` checkouts wait too, if the device told of none in so
    /// many parts that another likely would be in vain.
    fn wait_if_silent(&mut self, project_id: ProjectId, shown: &[PathBuf], now: Instant) {
        if !self.waits_for_answer(project_id) {
            return;
        }
        let Some(owed) = self.owed.get_mut(&project_id) else {
            return;
        };
        for checkout in shown {
            if let Some(due) = owed.get_mut(checkout)
                && *due == Due::AtOnce
            {
                // Before those asked for in vain.
                *due = Due::After(now);
            }
        }
    }

    /// Has what waited for the device read at once, as it was out of reach and
    /// came back: a fault may have gone with it.
    pub(super) fn reconnected(&mut self, project_id: ProjectId) {
        self.silent.remove(&project_id);
        if let Some(owed) = self.owed.get_mut(&project_id) {
            for due in owed.values_mut() {
                *due = Due::AtOnce;
            }
        }
    }

    /// Notes the `run` of the device's daemon that the window reached. After a
    /// restart, what waited is read as if the device had been out of reach:
    /// between two listings, neither of them finds it gone.
    pub(super) fn reached(&mut self, run: &crate::model::DaemonRun) {
        let before = self.run.replace(run.clone());
        if before.is_none_or(|before| before == *run) {
            return;
        }
        // An update restarts the daemon too, and may have taught it the request.
        self.outdated = None;
        let waiting = self.owed.keys().chain(self.silent.keys()).copied();
        for project_id in waiting.collect::<HashSet<_>>() {
            self.reconnected(project_id);
        }
    }

    /// Notes whether a read of `checkouts` that ended told of any, and returns
    /// for how long those it didn't tell of aren't asked for again.
    fn heard(
        &mut self,
        project_id: ProjectId,
        answer: Answer,
        checkouts: u32,
        retry: bool,
        took: Duration,
        now: Instant,
    ) -> Duration {
        let rest = took * REST;
        // As long after its share of the read as a project rests after its own.
        let share = rest / checkouts.max(1);
        let before = self.silent.get(&project_id).copied();
        if answer != Answer::Nothing {
            self.silent.remove(&project_id);
            if let Some(owed) = self.owed.get_mut(&project_id) {
                // It answers again, so those that waited for that go on. Those
                // asked for in vain do once one of them was told about.
                let left_out = self.left_out.get(&project_id);
                for (checkout, due) in owed.iter_mut() {
                    let in_vain = left_out.is_some_and(|left_out| left_out.contains(checkout));
                    if matches!(due, Due::After(_)) && (answer == Answer::Unanswered || !in_vain) {
                        *due = Due::AtOnce;
                    }
                }
            }
            return share;
        }
        if retry && !before.is_some_and(Silent::waits) {
            // Those that can't be read say nothing of the others.
            return rest;
        }
        let parts = before.map_or(0, |silent| silent.parts).saturating_add(1);
        let wait = share
            .saturating_mul(1 << (parts - 1).min(PART.ilog2()))
            .min(rest);
        self.silent.insert(
            project_id,
            Silent {
                parts,
                until: now + wait,
            },
        );
        wait
    }

    /// Whether the project was read and isn't to be read whole again yet.
    fn rests(&self, project_id: ProjectId) -> bool {
        matches!(self.projects.get(&project_id), Some(Read::Rests { .. }))
    }

    /// Records the end of an in-flight read, once [`Self::told`] of what it
    /// answered, and returns whether another read is owed because
    /// [`Self::wake`] arrived while it ran, or once something shows a checkout
    /// that is owed: see [`Self::rests`].
    fn finished(&mut self, project_id: ProjectId, outdated: bool, now: Instant) -> bool {
        self.outdated = outdated.then_some(now);
        let (at, stale, checkouts, owed, reading, rests, part, more, retry, answer) =
            match self.projects.remove(&project_id) {
                Some(Read::Asked {
                    at,
                    stale,
                    checkouts,
                    owed,
                    rests,
                    part,
                    more,
                    reading,
                    unanswered: _,
                    retry,
                    answer,
                }) => (
                    at, stale, checkouts, owed, reading, rests, part, more, retry, answer,
                ),
                Some(resting @ Read::Rests { .. }) => {
                    self.projects.insert(project_id, resting);
                    return false;
                }
                None => return false,
            };
        let took = now.saturating_duration_since(at);
        let wait = if reading.is_empty() {
            // It failed, and what it asked for waits already.
            took * REST
        } else {
            self.heard(project_id, answer, checkouts, retry, took, now)
        };
        let again = !outdated
            && (stale
                || self
                    .owed
                    .get(&project_id)
                    .is_some_and(|owed| owed.values().any(|due| *due == Due::AtOnce)));
        // One that changed and went unanswered is asked for again, as are all
        // of a part that told of nothing: they may be read once a fault ends.
        let unanswered = match answer {
            Answer::Nothing if !reading.is_empty() => reading,
            _ => owed.into_iter().collect(),
        };
        if !unanswered.is_empty() {
            let due = now + wait;
            let still = self.owed.entry(project_id).or_default();
            for checkout in unanswered {
                still.entry(checkout).or_insert(Due::After(due));
            }
        }
        if !stale {
            let until = match rests {
                // Each part adds its share, or a long read in many short ones
                // would hardly be followed by any rest.
                Some(rests) if part => rests.max(now) + took * REST,
                // Many can be owed at once, when a list of them is unfolded.
                Some(rests) => rests.max(now + took * REST),
                None => now + took * REST,
            };
            self.projects
                .insert(project_id, Read::Rests { until, more });
        }
        again
    }
}

impl Cagents {
    /// Asks the device what a project's checkouts hold, unless it is being
    /// asked already. If it was a moment ago, only those owed are asked for.
    pub(super) fn read_device_statuses(
        &mut self,
        project_id: ProjectId,
        asked: bool,
    ) -> Task<Message> {
        let Some(project) = self.sidebar_model.project(project_id) else {
            return Task::none();
        };
        if project.kind != ProjectKind::Git
            || project.worktrees.is_empty()
            || self.project_ui.closed.contains(&project.repository)
        {
            return Task::none();
        }
        let worktree = project.primary_worktree().to_path_buf();
        let inspected = self.inspected_device_checkouts();
        let (shown, hidden) = {
            let mut places = HashMap::new();
            for path in self.shown_device_checkouts(project, &inspected) {
                let next = places.len();
                places.entry(path).or_insert(next);
            }
            let (mut shown, hidden): (Vec<_>, Vec<_>) = project
                .worktrees
                .iter()
                .map(|row| row.path.clone())
                .partition(|path| places.contains_key(path.as_path()));
            shown.sort_by_key(|path| places.get(path.as_path()).copied());
            (shown, hidden)
        };
        let checkouts =
            self.device_ui
                .statuses
                .starts(project_id, shown, hidden, asked, Instant::now());
        if checkouts.is_empty() {
            return Task::none();
        }
        let request = RepositoryRequest::Statuses {
            worktree,
            checkouts,
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                cagents_source_control::answer_repository(request, &CancellationToken::default())?
                    .into_statuses()
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::DeviceStatusesRead { project_id, result }
        })
    }

    /// The checkouts the inspectors on screen show, and the active one.
    fn inspected_device_checkouts(&self) -> Vec<ActiveWorktreeKey> {
        // A folded Changes section counts from the row, and reads nothing.
        self.workspace
            .mounted_visibility()
            .filter(|(card, _)| self.pane_inspectors.is_visible(*card))
            .filter_map(|(card, _)| self.pane_worktree_key(card, &self.work_summary(card).scope))
            .chain(self.sidebar_state.active_worktree().cloned())
            .collect()
    }

    /// The checkouts of `project` whose changes and commits something on
    /// screen besides a row shows: those `inspected`, or a dialog that says
    /// what stays behind.
    fn named_device_checkouts<'a>(
        &'a self,
        project: &'a SidebarProject,
        inspected: &'a [ActiveWorktreeKey],
    ) -> impl Iterator<Item = &'a Path> {
        let new_worktree = self
            .dialogs
            .worktree
            .as_ref()
            .filter(|dialog| dialog.project_id == project.id)
            .map(|_| project.primary_worktree());
        let pull_request = self
            .dialogs
            .pull_request
            .as_ref()
            .filter(|dialog| dialog.project_id == project.id)
            .and_then(|dialog| dialog.worktree.as_deref());
        inspected
            .iter()
            .filter(move |key| key.project_id == project.id)
            .map(|key| key.canonical_path.as_path())
            .chain(new_worktree)
            .chain(pull_request)
    }

    /// The checkouts of `project` something on screen shows, some more than
    /// once, in the order they are worth reading: those named beside the
    /// list, then the rows from the top of the list, where a search has its
    /// best matches.
    fn shown_device_checkouts<'a>(
        &'a self,
        project: &'a SidebarProject,
        inspected: &'a [ActiveWorktreeKey],
    ) -> impl Iterator<Item = &'a Path> {
        let compact = self.projects_sidebar_mode() == SidebarMode::Compact;
        let pane = self
            .shows_worktrees_pane()
            .then_some(&project.worktrees)
            .into_iter()
            .flatten();
        self.named_device_checkouts(project, inspected).chain(
            self.sidebar_state
                .drawn_worktrees_in_order(project, compact)
                .into_iter()
                .chain(pane)
                .map(|row| row.path.as_path()),
        )
    }

    /// Those of [`Self::shown_device_checkouts`], for a read that ended.
    fn shown_device_checkout_paths(&self, project_id: ProjectId) -> Vec<PathBuf> {
        let inspected = self.inspected_device_checkouts();
        self.sidebar_model
            .project(project_id)
            .into_iter()
            .flat_map(|project| self.shown_device_checkouts(project, &inspected))
            .map(Path::to_path_buf)
            .collect()
    }

    /// Reads the checkouts that came into view in this update and were passed
    /// over or changed while nothing showed them.
    pub(super) fn read_device_statuses_shown(&mut self) -> Option<Task<Message>> {
        let statuses = &self.device_ui.statuses;
        if statuses.owed.is_empty() || statuses.typing.is_some() {
            return None;
        }
        let mut due = statuses.owing(Instant::now());
        if due.is_empty() {
            return None;
        }
        // Found once: this runs in every update while anything is owed. The
        // rows, each of which a search has to be matched with, are looked at
        // again only after a change to them or to what is owed.
        let inspected = self.inspected_device_checkouts();
        let rows = Rows {
            list: self.sidebar_state.list_revision(),
            projects: SharedRevisioned::revision(&self.sidebar_model.projects),
            owed: Revisioned::revision(&statuses.owed),
            compact: self.projects_sidebar_mode() == SidebarMode::Compact,
            pane: self.shows_worktrees_pane(),
            owing: due.clone(),
        };
        let looked = statuses.looked.as_ref() == Some(&rows);
        due.retain(|project_id| {
            self.sidebar_model
                .project(*project_id)
                .is_some_and(|project| {
                    let named = self.named_device_checkouts(project, &inspected);
                    if statuses.owes_any(*project_id, named) {
                        return true;
                    }
                    if looked {
                        return false;
                    }
                    let drawn = if rows.pane {
                        project.worktrees.iter().collect()
                    } else {
                        self.sidebar_state.drawn_worktrees(project, rows.compact)
                    };
                    statuses.owes_any(*project_id, drawn.into_iter().map(|row| row.path.as_path()))
                })
        });
        if due.is_empty() {
            self.device_ui.statuses.looked = Some(rows);
            return None;
        }
        Some(Task::batch(due.into_iter().map(|project_id| {
            self.read_device_statuses(project_id, false)
        })))
    }

    /// Holds back the reads of what a search finds until typing it pauses:
    /// its first letter finds nearly every checkout.
    pub(super) fn settle_device_statuses_search(&mut self, query: &str) -> Task<Message> {
        let statuses = &mut self.device_ui.statuses;
        if query.trim().is_empty() || statuses.owed.is_empty() {
            statuses.typing = None;
            return Task::none();
        }
        let (pause, timer) = cosmic::task::future(async {
            tokio::time::sleep(source_control_ui::DEVICE_SEARCH_SETTLE).await;
            Message::DeviceStatusesSearchSettled
        })
        .abortable();
        statuses.typing = Some(timer.abort_on_drop());
        pause
    }

    /// Typing paused, and the end of this update reads what the search found.
    pub(super) fn device_statuses_search_settled(&mut self) {
        self.device_ui.statuses.typing = None;
    }

    /// Has the checkouts read that a change made from this window, in the one
    /// `key` names, can have changed. A transfer changes every one: what
    /// reached or came from a remote is compared with each branch that
    /// follows it.
    pub(super) fn owe_device_statuses_after(
        &mut self,
        key: &ActiveWorktreeKey,
        kind: MutationKind,
    ) {
        if matches!(
            kind,
            MutationKind::Push | MutationKind::Fetch | MutationKind::Pull
        ) {
            self.device_ui.statuses.wake(key.project_id);
            return;
        }
        let checkout = self
            .sidebar_model
            .project(key.project_id)
            .and_then(|project| {
                project
                    .worktrees
                    .iter()
                    .find(|row| row.id == key.worktree_id)
            })
            .map(|row| row.path.clone());
        self.device_ui.statuses.owe(key.project_id, checkout);
    }

    /// Shows what the device's checkouts hold on their rows. A read that
    /// failed leaves them as they are: the project's own read says when the
    /// device can't be reached.
    pub(super) fn device_statuses_read(
        &mut self,
        project_id: ProjectId,
        result: Result<Vec<(PathBuf, StatusSnapshot)>, String>,
    ) -> Task<Message> {
        let outdated =
            matches!(&result, Err(error) if cagents_source_control::predates_request(error));
        match result {
            Ok(statuses) => self.apply_device_statuses(project_id, statuses),
            Err(error) => {
                tracing::debug!(%error, "a device's checkouts weren't read");
                let shown = self.shown_device_checkout_paths(project_id);
                self.device_ui.statuses.failed(project_id, &shown);
            }
        }
        let now = Instant::now();
        let again = self.device_ui.statuses.finished(project_id, outdated, now);
        if self.device_ui.statuses.waits_for_answer(project_id) {
            let shown = self.shown_device_checkout_paths(project_id);
            self.device_ui
                .statuses
                .wait_if_silent(project_id, &shown, now);
        }
        // While the project rests, `read_device_statuses_shown` reads what is
        // owed at the end of this update, and only if something shows it.
        if again && !self.device_ui.statuses.rests(project_id) {
            self.read_device_statuses(project_id, false)
        } else {
            Task::none()
        }
    }

    fn apply_device_statuses(
        &mut self,
        project_id: ProjectId,
        statuses: Vec<(PathBuf, StatusSnapshot)>,
    ) {
        // The Changes panel reads its own checkout sooner and in full.
        let panel = self
            .sidebar_model
            .source_control
            .as_ref()
            .filter(|source| {
                source.key.project_id == project_id && source.source_snapshot().is_some()
            })
            .map(|source| source.key.canonical_path.clone());
        let Some(index) = self
            .sidebar_model
            .projects
            .iter()
            .position(|project| project.id == project_id && project.kind == ProjectKind::Git)
        else {
            return;
        };
        for (path, status) in statuses {
            self.device_ui.statuses.told(project_id, &path);
            if panel.as_ref() == Some(&path) {
                continue;
            }
            // Only a row that changes is touched, so the sidebar is drawn
            // again only for one.
            let changed = self.sidebar_model.projects[index]
                .worktrees
                .iter()
                .position(|row| row.path == path && !row.shows_status(&status));
            if let Some(row) = changed {
                self.sidebar_model.projects[index].worktrees[row].apply_status(&status);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl State {
        /// [`State::starts`] for a project of one checkout.
        fn begins(&mut self, project_id: ProjectId, asked: bool, now: Instant) -> bool {
            !self
                .starts(project_id, vec!["/a".into()], Vec::new(), asked, now)
                .is_empty()
        }
    }

    #[test]
    fn a_slow_device_rests_between_reads_unless_someone_asks() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        assert!(state.begins(project, false, start));
        assert!(!state.begins(project, true, after(1)), "still being read");
        state.finished(project, false, after(2));
        assert!(!state.begins(project, false, after(41)));
        assert!(state.begins(project, true, after(3)));
        state.finished(project, false, after(4));
        assert!(state.begins(project, false, after(24)));
    }

    #[test]
    fn a_checkout_the_last_read_did_not_get_to_is_read_first() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let all = || paths(&["/a", "/b", "/c"]);
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, start),
            all()
        );
        for told in ["/a", "/b"] {
            state.told(project, Path::new(told));
        }
        state.finished(project, false, start);
        assert_eq!(
            state.starts(project, all(), Vec::new(), true, start),
            paths(&["/c", "/a", "/b"])
        );
    }

    #[test]
    fn a_checkout_that_changed_is_read_while_the_others_rest() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let all = || paths(&["/a", "/b", "/c"]);
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, start),
            all()
        );
        tell(&mut state, project, &all());
        assert!(!state.finished(project, false, after(10)));

        // One that has since gone is not asked for.
        state.owe(project, paths(&["/b", "/gone"]));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(11)),
            paths(&["/b"])
        );
        state.told(project, Path::new("/b"));
        // Another changes meanwhile, and is read next.
        state.owe(project, paths(&["/c"]));
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(12))
                .is_empty()
        );
        assert!(state.finished(project, false, after(13)));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(13)),
            paths(&["/c"])
        );
        state.told(project, Path::new("/c"));
        assert!(!state.finished(project, false, after(14)));

        // The project rests as long as its own read asked for.
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(209))
                .is_empty()
        );
        assert_eq!(
            state
                .starts(project, all(), Vec::new(), false, after(210))
                .len(),
            3
        );
    }

    #[test]
    fn a_changed_checkout_that_went_unanswered_is_asked_for_again_later() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let all = || paths(&["/a", "/b", "/c", "/d"]);

        // A read of them all fails, or leaves out one that had changed.
        state.owe(project, paths(&["/b", "/c"]));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, start).len(),
            4
        );
        state.told(project, Path::new("/c"));
        assert!(!state.finished(project, false, after(4)), "not at once");
        // Its share of the read is a second, so it waits twenty.
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(23))
                .is_empty()
        );
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(24)),
            paths(&["/b"])
        );
        // A read of it alone is no different.
        assert!(!state.finished(project, false, after(25)));
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(44))
                .is_empty()
        );
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(45)),
            paths(&["/b"])
        );
        // One that changes again doesn't wait.
        assert!(!state.finished(project, false, after(46)));
        state.owe(project, paths(&["/b"]));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(47)),
            paths(&["/b"])
        );
        state.told(project, Path::new("/b"));
        assert!(!state.finished(project, false, after(48)));
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(83))
                .is_empty()
        );
    }

    #[test]
    fn all_checkouts_are_read_after_a_read_of_some_if_someone_asked_or_any_changed() {
        for asked in [true, false] {
            let mut state = State::default();
            let project = ProjectId::new();
            let start = Instant::now();
            let after = |seconds| start + Duration::from_secs(seconds);
            let all = || ["/a", "/b"].map(PathBuf::from).to_vec();
            assert_eq!(
                state.starts(project, all(), Vec::new(), false, start).len(),
                2
            );
            assert!(!state.finished(project, false, after(10)));
            state.owe(project, [PathBuf::from("/b")]);
            assert_eq!(
                state
                    .starts(project, all(), Vec::new(), false, after(11))
                    .len(),
                1
            );
            if asked {
                assert!(
                    state
                        .starts(project, all(), Vec::new(), true, after(12))
                        .is_empty()
                );
            } else {
                state.wake(project);
            }
            assert!(state.finished(project, false, after(13)));
            assert_eq!(
                state
                    .starts(project, all(), Vec::new(), false, after(13))
                    .len(),
                2
            );
            // The changed one went unanswered twice, and is still owed.
            state.told(project, Path::new("/a"));
            assert!(!state.finished(project, false, after(15)));
            assert_eq!(
                state.starts(project, all(), Vec::new(), false, after(35)),
                [PathBuf::from("/b")]
            );
        }
    }

    /// So many checkouts that a read of them takes three parts.
    fn many() -> Vec<PathBuf> {
        (0..PART * 2 + 8)
            .map(|index| PathBuf::from(format!("/{index}")))
            .collect()
    }

    fn tell(state: &mut State, project: ProjectId, checkouts: &[PathBuf]) {
        for checkout in checkouts {
            state.told(project, checkout);
        }
    }

    #[test]
    fn many_checkouts_are_read_in_parts_and_rest_for_them_all() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        for (part, begins, ends) in [(0, 0, 2), (1, 2, 4), (2, 4, 5)] {
            let read = state.starts(project, many(), Vec::new(), false, after(begins));
            assert_eq!(read, many().chunks(PART).nth(part).unwrap());
            tell(&mut state, project, &read);
            assert_eq!(state.finished(project, false, after(ends)), part < 2);
        }
        assert!(state.owing(after(5)).is_empty());
        // One that changes meanwhile is read, and doesn't lengthen the rest.
        state.owe(project, [PathBuf::from("/20")]);
        assert_eq!(
            state.starts(project, many(), Vec::new(), false, after(60)),
            [PathBuf::from("/20")]
        );
        state.told(project, Path::new("/20"));
        assert!(!state.finished(project, false, after(61)));
        // Twenty times the five seconds they took, from the end of the first.
        assert!(
            state
                .starts(project, many(), Vec::new(), false, after(101))
                .is_empty()
        );
        assert_eq!(
            state.starts(project, many(), Vec::new(), false, after(102)),
            many()[..PART]
        );
    }

    #[test]
    fn the_next_part_reads_what_is_shown_by_then() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let read = state.starts(project, many(), Vec::new(), false, start);
        tell(&mut state, project, &read);
        assert!(state.finished(project, false, after(2)));

        // The search was narrowed to one read already and one that wasn't.
        let (found, others): (Vec<_>, Vec<_>) = many()
            .into_iter()
            .partition(|path| ["/3", "/30"].contains(&path.to_str().unwrap()));
        let read = state.starts(project, found.clone(), others.clone(), false, after(2));
        assert_eq!(read, [PathBuf::from("/30")]);
        tell(&mut state, project, &read);
        state.finished(project, false, after(3));
        assert!(
            state
                .starts(project, found, others, false, after(3))
                .is_empty()
        );

        // Widened again, only the ones never read are.
        let read = state.starts(project, many(), Vec::new(), false, after(4));
        let unread = many()
            .into_iter()
            .skip(PART)
            .filter(|path| path != Path::new("/30"));
        assert_eq!(read, unread.take(PART).collect::<Vec<_>>());
    }

    #[test]
    fn a_read_that_fails_is_not_followed_by_its_other_parts_at_once() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        state.starts(project, many(), Vec::new(), false, start);
        state.failed(project, &many());
        assert!(!state.finished(project, false, after(2)));
        assert!(state.owing(after(3)).is_empty());
        // Nor by one that something else has read.
        state.owe(project, [PathBuf::from("/20")]);
        assert_eq!(
            state.starts(project, many(), Vec::new(), false, after(3)),
            [PathBuf::from("/20")]
        );
        state.told(project, Path::new("/20"));
        assert!(!state.finished(project, false, after(4)));
        state.owe(project, [PathBuf::from("/20")]);
        // The project's next listing has them all read, from the first.
        state.listed(project, Vec::new(), HashSet::new());
        for (part, ends) in [(0, 5), (1, 6), (2, 7)] {
            let read = state.starts(project, many(), Vec::new(), false, after(ends - 1));
            assert_eq!(read, many().chunks(PART).nth(part).unwrap());
            tell(&mut state, project, &read);
            assert_eq!(state.finished(project, false, after(ends)), part < 2);
        }
    }

    #[test]
    fn the_first_rows_are_read_first_after_a_slow_failure() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let hidden = || vec![PathBuf::from("/hidden")];
        // None of them was owed, as in any read after the first.
        assert_eq!(
            state.starts(project, many(), hidden(), false, start),
            many()[..PART]
        );
        state.failed(project, &many());
        state.finished(project, false, after(30));
        assert!(!state.owes_any(project, many().iter().map(PathBuf::as_path)));
        state.listed(project, Vec::new(), HashSet::new());
        assert_eq!(
            state.starts(project, many(), hidden(), false, after(60)),
            many()[..PART]
        );
    }

    #[test]
    fn checkouts_that_go_unanswered_do_not_hold_up_the_others() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        state.owe(project, many());
        // The device can read none of the first part.
        assert_eq!(
            state.starts(project, many(), Vec::new(), false, start),
            many()[..PART]
        );
        assert!(state.finished(project, false, after(1)));
        let read = state.starts(project, many(), Vec::new(), false, after(1));
        assert_eq!(read, many()[PART..PART * 2]);
        tell(&mut state, project, &read);
        assert!(state.finished(project, false, after(10)));
        // By now they may be asked for again, but only beside the rest.
        let read = state.starts(project, many(), Vec::new(), false, after(10));
        assert_eq!(read.len(), PART);
        assert!(many()[PART * 2..].iter().all(|path| read.contains(path)));
        tell(&mut state, project, &read);
        // Those can be read now, so the last of them are too.
        assert!(state.finished(project, false, after(11)));
        let last = state.starts(project, many(), Vec::new(), false, after(11));
        assert_eq!(last, many()[PART / 2..PART]);
        tell(&mut state, project, &last);
        assert!(!state.finished(project, false, after(12)));
        assert!(state.owing(after(100_000)).is_empty());
    }

    fn rows(count: usize) -> Vec<PathBuf> {
        (0..count)
            .map(|index| PathBuf::from(format!("/{index}")))
            .collect()
    }

    /// Reads as the window does after a listing or, if someone `asked`, a
    /// Refresh, until it asks for no more. Each part takes `took`, and tells of
    /// the checkouts that `readable` says it can.
    fn read_after_listing(
        state: &mut State,
        project: ProjectId,
        shown: &[PathBuf],
        asked: bool,
        now: &mut Instant,
        took: Duration,
        readable: impl Fn(&Path) -> bool,
    ) -> Vec<Vec<PathBuf>> {
        state.listed(project, Vec::new(), HashSet::new());
        let mut parts = Vec::new();
        let mut part = state.starts(project, shown.to_vec(), Vec::new(), asked, *now);
        while !part.is_empty() {
            assert!(parts.len() < shown.len(), "reads without end");
            *now += took;
            for checkout in part.iter().filter(|checkout| readable(checkout)) {
                state.told(project, checkout);
            }
            parts.push(part);
            let again = state.finished(project, false, *now);
            state.wait_if_silent(project, shown, *now);
            let more = again && !state.rests(project)
                || state.owes_any(project, shown.iter().map(PathBuf::as_path));
            part = if more {
                state.starts(project, shown.to_vec(), Vec::new(), false, *now)
            } else {
                Vec::new()
            };
        }
        parts
    }

    #[test]
    fn a_device_that_tells_of_nothing_is_asked_less_and_less() {
        let shown = rows(1000);
        let minute = Duration::from_secs(60);
        // One whose Git hangs, and one that fails at once.
        for (took, most) in [(minute, 18), (Duration::from_millis(10), 301)] {
            let mut state = State::default();
            let project = ProjectId::new();
            let start = Instant::now();
            let mut now = start;
            let mut parts = Vec::new();
            while now < start + minute * 300 {
                let read =
                    read_after_listing(&mut state, project, &shown, false, &mut now, took, |_| {
                        false
                    });
                parts.push(read.len());
                now += minute;
            }
            assert_eq!(parts[0], 2, "{took:?}");
            assert!(parts[1..].iter().all(|parts| *parts <= 1), "{took:?}");
            assert!(parts.iter().sum::<usize>() <= most, "{took:?}: {parts:?}");
        }
    }

    #[test]
    fn every_checkout_is_read_once_a_silent_device_answers_again() {
        let shown = rows(1000);
        let minute = Duration::from_secs(60);
        for took in [minute, Duration::from_millis(10)] {
            // However many parts went unanswered, those asked for in vain and
            // the others are all read after one that is answered.
            for silent in 1..6 {
                for asked in [false, true] {
                    let mut state = State::default();
                    let project = ProjectId::new();
                    let mut now = Instant::now();
                    let mut read = |state: &mut State, asked, answers: bool| {
                        let parts = read_after_listing(
                            state,
                            project,
                            &shown,
                            asked,
                            &mut now,
                            if answers { minute / 30 } else { took },
                            |_| answers,
                        );
                        now += minute;
                        parts
                    };
                    let mut left = silent;
                    while left > 0 {
                        left -= usize::from(!read(&mut state, false, false).is_empty());
                    }
                    // Without a Refresh, once the wait is over.
                    let mut parts = read(&mut state, asked, true);
                    while parts.is_empty() {
                        parts = read(&mut state, false, true);
                    }
                    if asked {
                        assert_eq!(parts[0], shown[..PART], "{took:?} {silent}");
                    }
                    let mut told = parts.into_iter().flatten().collect::<HashSet<_>>();
                    // Those asked for in vain may have to wait for a listing.
                    told.extend(read(&mut state, false, true).into_iter().flatten());
                    assert_eq!(told.len(), shown.len(), "{took:?} {silent} {asked}");
                    assert!(state.silent.is_empty());
                }
            }
        }
    }

    #[test]
    fn a_part_that_hangs_alone_is_read_soon_after() {
        let shown = rows(1000);
        let minute = Duration::from_secs(60);
        for part in [0, 1, 30] {
            let mut state = State::default();
            let project = ProjectId::new();
            let start = Instant::now();
            let mut now = start;
            let hung = &shown[PART * part..PART * (part + 1)];
            state.listed(project, Vec::new(), HashSet::new());
            let mut read = state.starts(project, shown.clone(), Vec::new(), false, now);
            while !read.is_empty() {
                if read == hung {
                    now += minute;
                } else {
                    now += minute / 30;
                    tell(&mut state, project, &read);
                }
                state.finished(project, false, now);
                state.wait_if_silent(project, &shown, now);
                read = if state.owes_any(project, shown.iter().map(PathBuf::as_path)) {
                    state.starts(project, shown.clone(), Vec::new(), false, now)
                } else {
                    Vec::new()
                };
            }
            // Two listings later at most, long before the project's rest ends.
            for _ in 0..2 {
                now += minute;
                let took = minute / 30;
                read_after_listing(&mut state, project, &shown, false, &mut now, took, |_| true);
            }
            let left = &state.left_out[&project];
            assert!(left.is_empty(), "{part}: {}", left.len());
        }
    }

    #[test]
    fn a_checkout_that_changed_is_read_before_those_that_hang() {
        let mut state = State::default();
        let project = ProjectId::new();
        let mut now = Instant::now();
        let shown = rows(PART * 2);
        let (hung, others) = shown.split_at(PART);
        assert_eq!(
            state.starts(project, shown.clone(), Vec::new(), false, now),
            hung
        );
        now += Duration::from_secs(60);
        state.finished(project, false, now);
        assert_eq!(
            state.starts(project, shown.clone(), Vec::new(), false, now),
            others
        );
        now += Duration::from_secs(2);
        tell(&mut state, project, others);
        state.finished(project, false, now);
        // Those that hung are due again when one of the others changes.
        now += Duration::from_secs(120);
        state.owe(project, [others[3].clone()]);
        let part = state.starts(project, shown.clone(), Vec::new(), false, now);
        assert_eq!(part[0], others[3]);
        assert_eq!(part[1..], hung[..PART - 1]);
    }

    #[test]
    fn first_rows_that_cannot_be_read_do_not_hold_up_the_others() {
        let shown = rows(300);
        let minute = Duration::from_secs(60);
        let at_once = Duration::from_millis(10);
        for (took, unreadable, most) in [
            (minute, PART * 2, 5),
            (minute, PART * 5, 40),
            (at_once, PART * 2, 3),
            (at_once, PART * 5, 6),
        ] {
            let mut state = State::default();
            let project = ProjectId::new();
            let mut now = Instant::now();
            let mut told = HashSet::new();
            let mut listings = 0;
            while told.len() < shown.len() - unreadable {
                listings += 1;
                assert!(listings <= most, "{took:?} {unreadable}: {}", told.len());
                let parts = read_after_listing(
                    &mut state,
                    project,
                    &shown,
                    false,
                    &mut now,
                    took,
                    |path| !shown[..unreadable].iter().any(|row| row == path),
                );
                told.extend(
                    parts
                        .into_iter()
                        .flatten()
                        .filter(|path| !shown[..unreadable].contains(path)),
                );
                now += minute;
            }
        }
    }

    #[test]
    fn a_change_does_not_have_rows_that_hang_asked_for_again() {
        let shown = rows(1000);
        let hang = |path: &Path| shown[..PART * 2].iter().any(|row| row == path);
        let mut state = State::default();
        let project = ProjectId::new();
        let minute = Duration::from_secs(60);
        let start = Instant::now();
        let mut now = start;
        let mut in_vain = 0;
        for listing in 0.. {
            if now >= start + minute * 300 {
                break;
            }
            // One of the others changes every five minutes or so.
            if listing % 5 == 4 {
                state.owe(project, [shown[900].clone()]);
            }
            let parts = read_after_listing(
                &mut state,
                project,
                &shown,
                false,
                &mut now,
                Duration::from_secs(10),
                |path| !hang(path),
            );
            in_vain += parts
                .iter()
                .filter(|part| part.iter().all(|path| hang(path)))
                .count();
            now += minute;
        }
        assert!(in_vain <= 120, "{in_vain}");
    }

    #[test]
    fn a_checkout_that_changes_is_read_while_a_silent_device_is_waited_for() {
        let mut state = State::default();
        let project = ProjectId::new();
        let mut now = Instant::now();
        let took = Duration::from_secs(60);
        let shown = many();
        read_after_listing(&mut state, project, &shown, false, &mut now, took, |_| {
            false
        });
        let last = shown.last().unwrap();
        state.owe(project, [last.clone()]);
        assert_eq!(
            state.starts(project, shown.clone(), Vec::new(), false, now),
            [last.clone()]
        );
        // The device answers, so the others not asked for yet are read. Those
        // asked for in vain wait for a listing: they may be at fault.
        now += Duration::from_secs(1);
        state.told(project, last);
        assert!(state.finished(project, false, now));
        assert_eq!(
            state.starts(project, shown.clone(), Vec::new(), false, now),
            shown[PART * 2..shown.len() - 1]
        );
    }

    #[test]
    fn refresh_reaches_a_checkout_cut_short_that_is_hidden_or_while_a_read_runs() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let (a, b) = (PathBuf::from("/a"), PathBuf::from("/b"));
        let locked = || HashSet::from([PathBuf::from("/b")]);
        let hides = |state: &mut State, asked, now| {
            state.starts(project, vec![a.clone()], vec![b.clone()], asked, now)
        };
        let shows = |state: &mut State, now| {
            state.starts(project, vec![a.clone(), b.clone()], Vec::new(), false, now)
        };
        state.listed(project, vec![a.clone(), b.clone()], locked());
        assert_eq!(hides(&mut state, false, start), [a.clone()]);
        assert!(hides(&mut state, true, after(1)).is_empty(), "being read");
        state.told(project, &a);
        state.finished(project, false, after(2));
        assert!(hides(&mut state, false, after(2)).is_empty());

        // Git still locks it when its row comes into view.
        state.listed(project, Vec::new(), locked());
        assert!(state.owes_any(project, [b.as_path()]));
        assert_eq!(shows(&mut state, after(3)), [b.clone()]);
        state.told(project, &b);
        assert!(!state.finished(project, false, after(4)));

        // That was the read asked for. The next waits for Git or another.
        state.listed(project, Vec::new(), locked());
        state.wake(project);
        assert_eq!(shows(&mut state, after(5)), [a.clone()]);
        state.told(project, &a);
        assert!(!state.finished(project, false, after(6)));
        state.listed(project, Vec::new(), HashSet::new());
        assert_eq!(shows(&mut state, after(7)), [b.clone()]);
    }

    #[test]
    fn a_checkout_nothing_shows_is_read_once_it_is_shown() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let tell = |state: &mut State, names: &[&str]| {
            for name in names {
                state.told(project, Path::new(name));
            }
        };
        let a = || paths(&["/a"]);
        assert_eq!(
            state.starts(project, a(), paths(&["/b", "/c"]), false, start),
            a()
        );
        tell(&mut state, &["/a"]);
        state.finished(project, false, after(10));
        assert!(!state.owes_any(project, [Path::new("/a")]));
        // Nothing is read for one that changed out of view.
        state.owe(project, paths(&["/b"]));
        assert!(
            state
                .starts(project, a(), paths(&["/b", "/c"]), false, after(11))
                .is_empty()
        );

        // The list is unfolded.
        assert_eq!(state.owing(after(12)), [project]);
        assert!(state.owes_any(project, [Path::new("/a"), Path::new("/c")]));
        let all = || paths(&["/a", "/b", "/c"]);
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(12)),
            paths(&["/b", "/c"])
        );
        assert!(state.owing(after(12)).is_empty(), "being read");
        tell(&mut state, &["/b"]);
        assert!(!state.finished(project, false, after(112)));
        // The one left out waits for a listing, so it isn't asked for over
        // and over, and the others rest after so long a read.
        assert!(state.owing(after(100_000)).is_empty());
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(1_111))
                .is_empty()
        );
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, after(1_112)),
            paths(&["/c"])
        );
        tell(&mut state, &["/c"]);
        state.finished(project, false, after(1_113));
        assert!(
            state
                .starts(project, all(), Vec::new(), false, after(2_111))
                .is_empty()
        );
        assert_eq!(
            state
                .starts(project, all(), Vec::new(), false, after(2_112))
                .len(),
            3
        );
    }

    #[test]
    fn a_checkout_git_is_still_writing_is_read_once_it_is_done() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let all = || ["/a", "/b"].map(PathBuf::from).to_vec();
        state.listed(project, all(), HashSet::from(["/b".into()]));
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, start),
            [PathBuf::from("/a")]
        );
        state.told(project, Path::new("/a"));
        state.finished(project, false, start + Duration::from_secs(1));
        assert!(state.owing(start).is_empty());
        // Nor does a read of them all ask for it, unless someone did.
        let asked = start + Duration::from_secs(2);
        state.wake(project);
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, asked),
            [PathBuf::from("/a")]
        );
        state.told(project, Path::new("/a"));
        state.finished(project, false, asked);
        assert_eq!(
            state.starts(project, all(), Vec::new(), true, asked).len(),
            2
        );
        state.told(project, Path::new("/a"));
        state.told(project, Path::new("/b"));
        state.finished(project, false, asked + Duration::from_secs(10));

        state.listed(project, Vec::new(), HashSet::new());
        let done = asked + Duration::from_secs(11);
        assert_eq!(
            state.starts(project, all(), Vec::new(), false, done),
            [PathBuf::from("/b")]
        );
    }

    #[test]
    fn checkouts_changed_while_all_were_hidden_are_read_once_shown() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        assert!(state.begins(project, false, start));
        state.told(project, Path::new("/a"));
        state.finished(project, false, start + Duration::from_secs(10));
        // A push may have changed any of them, and none has a row.
        let later = start + Duration::from_secs(11);
        state.wake(project);
        assert!(
            state
                .starts(project, Vec::new(), vec!["/a".into()], false, later)
                .is_empty()
        );
        assert_eq!(state.owing(later), [project]);
        assert!(state.owes_any(project, [Path::new("/a")]));
        assert!(state.begins(project, false, later));
    }

    #[test]
    fn a_read_of_every_checkout_pays_what_is_owed() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        state.owe(project, [PathBuf::from("/a")]);
        assert!(state.begins(project, false, start));
        state.told(project, Path::new("/a"));
        assert!(!state.finished(project, false, start + Duration::from_secs(1)));
        assert!(!state.begins(project, false, start + Duration::from_secs(2)));
    }

    #[test]
    fn a_change_to_any_checkout_ends_the_rest_but_not_a_read() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        assert!(state.begins(project, false, start));
        state.wake(project);
        assert!(!state.begins(project, false, start), "still being read");
        assert!(
            state.finished(project, false, start + Duration::from_secs(5)),
            "a wake during an in-flight read requests an immediate reread"
        );
        assert!(state.begins(project, false, start + Duration::from_secs(5)));
        assert!(!state.finished(project, false, start + Duration::from_secs(6)));
        assert!(!state.begins(project, false, start + Duration::from_secs(7)));
        state.wake(project);
        assert!(state.begins(project, false, start + Duration::from_secs(7)));
    }

    fn remote_project_app() -> (Cagents, ProjectId) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project_id = ProjectId::new();
        let key = ActiveWorktreeKey {
            project_id,
            worktree_id: crate::model::WorktreeId::new(),
            canonical_path: PathBuf::from("/remote/repo"),
        };
        app.sidebar_model = SidebarModel::ready(
            sidebar::SidebarMode::Expanded,
            vec![sidebar::SidebarProject::new(
                project_id,
                crate::repository::RepositoryId::new(),
                "Remote".into(),
                PathBuf::from("/remote/repo/.git"),
                vec![sidebar::test_support::panel_worktree(&key, "main")],
                Vec::new(),
            )],
        );
        app.sidebar_state
            .set_sidebar_worktrees(crate::settings::SidebarWorktrees::Expanded);
        (app, project_id)
    }

    #[test]
    fn waking_during_an_in_flight_read_schedules_a_follow_up_read() {
        let (mut app, project_id) = remote_project_app();
        let initial = app.read_device_statuses(project_id, false);
        assert!(initial.units() > 0);
        // A mutation finishes while the earlier status read is still in flight.
        app.device_ui.statuses.wake(project_id);
        assert_eq!(app.read_device_statuses(project_id, false).units(), 0);
        // When the stale read lands, it immediately schedules a fresh read.
        let follow_up = app.device_statuses_read(project_id, Ok(Vec::new()));
        assert!(
            follow_up.units() > 0,
            "completing a stale in-flight read must immediately schedule a fresh read"
        );
        // Without another wake, completing the follow-up rests normally.
        assert_eq!(
            app.device_statuses_read(project_id, Ok(Vec::new())).units(),
            0
        );
    }

    #[test]
    fn waking_during_an_in_flight_read_that_fails_schedules_a_follow_up_read() {
        let (mut app, project_id) = remote_project_app();
        let initial = app.read_device_statuses(project_id, false);
        assert!(initial.units() > 0);
        // A mutation finishes while the earlier status read is still in flight.
        app.device_ui.statuses.wake(project_id);
        assert_eq!(app.read_device_statuses(project_id, false).units(), 0);
        // If the stale read fails with a normal error, the pending reread still runs.
        let follow_up = app.device_statuses_read(project_id, Err("temporary error".into()));
        assert!(
            follow_up.units() > 0,
            "a stale in-flight read ending in a normal error must still schedule a fresh read"
        );
        // Without another wake, a subsequent error does not loop.
        assert_eq!(
            app.device_statuses_read(project_id, Err("still failing".into()))
                .units(),
            0,
            "a non-stale error must not spin in a retry loop"
        );
    }

    #[test]
    fn non_stale_error_does_not_immediately_reread() {
        let (mut app, project_id) = remote_project_app();
        assert!(app.read_device_statuses(project_id, false).units() > 0);
        assert_eq!(
            app.device_statuses_read(project_id, Err("device disconnected".into()))
                .units(),
            0,
            "an ordinary non-stale error must not immediately reread"
        );
    }

    #[test]
    fn stale_outdated_error_honors_backoff_instead_of_rereading() {
        let (mut app, project_id) = remote_project_app();
        assert!(app.read_device_statuses(project_id, false).units() > 0);
        app.device_ui.statuses.wake(project_id);
        let outdated = format!(
            "{}: unknown variant `Statuses`",
            cagents_source_control::UNREADABLE_REQUEST
        );
        assert_eq!(
            app.device_statuses_read(project_id, Err(outdated)).units(),
            0,
            "a device that predates the request must honor outdated backoff instead of rereading"
        );
        assert_eq!(
            app.read_device_statuses(project_id, false).units(),
            0,
            "background reads stay backed off while the device is marked outdated"
        );
        assert!(
            app.read_device_statuses(project_id, true).units() > 0,
            "an explicit refresh still bypasses outdated backoff"
        );
    }

    /// What the next read of the project asks the device for.
    fn next_read(app: &mut Cagents, project_id: ProjectId) -> Vec<PathBuf> {
        let project = app.sidebar_model.project(project_id).unwrap();
        let checkouts = project
            .worktrees
            .iter()
            .map(|row| row.path.clone())
            .collect();
        (app.device_ui.statuses).starts(project_id, checkouts, Vec::new(), false, Instant::now())
    }

    /// Answers for every checkout, slowly enough that the project rests.
    fn answer(app: &mut Cagents, project_id: ProjectId, checkouts: &[PathBuf]) {
        if let Some(Read::Asked { at, .. }) = app.device_ui.statuses.projects.get_mut(&project_id) {
            *at -= Duration::from_secs(60);
        }
        let statuses = checkouts
            .iter()
            .map(|path| (path.clone(), StatusSnapshot::default()))
            .collect();
        drop(app.device_statuses_read(project_id, Ok(statuses)));
    }

    #[test]
    fn a_listing_has_only_the_checkouts_it_changed_read() {
        use crate::device_service::{Navigation, NavigationWorktree};
        let repository = PathBuf::from("/device/repo/.git");
        let row = |name: &str, branch: &str, reason: Option<&str>| NavigationWorktree {
            path: PathBuf::from("/device").join(name),
            branch: Some(format!("refs/heads/{branch}")),
            locked: reason.is_some(),
            lock_reason: reason.map(Into::into),
            ..Default::default()
        };
        let (mut app, project_id) = remote_project_app();
        app.sidebar_model.projects[0].repository = repository.clone();
        let mut generation = 0;
        let mut list = |app: &mut Cagents, worktrees: Vec<NavigationWorktree>| {
            generation += 1;
            app.repository_load
                .generations
                .insert(project_id, generation);
            drop(app.device_project_loaded(
                project_id,
                generation,
                Ok(Navigation {
                    repository: repository.clone(),
                    worktrees,
                }),
            ));
        };
        let reading = |app: &Cagents| match app.device_ui.statuses.projects.get(&project_id) {
            Some(Read::Asked { owed, rests, .. }) => {
                assert!(rests.is_some(), "only the changed ones");
                let mut owed = owed.iter().cloned().collect::<Vec<_>>();
                owed.sort();
                owed
            }
            _ => Vec::new(),
        };
        let paths = |names: &[&str]| {
            names
                .iter()
                .map(|name| PathBuf::from("/device").join(name))
                .collect::<Vec<_>>()
        };

        let main = || row("repo", "main", None);
        list(&mut app, vec![main(), row("b", "b", None)]);
        answer(&mut app, project_id, &paths(&["repo", "b"]));
        list(&mut app, vec![main(), row("b", "b", None)]);
        assert!(reading(&app).is_empty(), "nothing changed");

        // Git is still writing the files of the one that appeared.
        let written = Some("initializing");
        list(
            &mut app,
            vec![main(), row("b", "b", None), row("c", "c", written)],
        );
        assert!(reading(&app).is_empty());
        list(
            &mut app,
            vec![main(), row("b", "b2", None), row("c", "c", None)],
        );
        assert_eq!(reading(&app), paths(&["b", "c"]));
        answer(&mut app, project_id, &paths(&["b", "c"]));
        list(
            &mut app,
            vec![main(), row("b", "b2", None), row("c", "c", None)],
        );
        assert!(reading(&app).is_empty());
    }

    #[test]
    fn a_checkout_is_read_once_its_row_is_drawn() {
        use crate::settings::SidebarWorktrees;
        let (mut app, project_id) = remote_project_app();
        let main = app.sidebar_model.projects[0].worktrees[0].path.clone();
        let mut other = app.sidebar_model.projects[0].worktrees[0].clone();
        other.id = crate::model::WorktreeId::new();
        other.path = "/device/other".into();
        app.sidebar_model.projects[0].worktrees.push(other.clone());
        let asked_for = |app: &Cagents| match app.device_ui.statuses.projects.get(&project_id) {
            Some(Read::Asked { checkouts, .. }) => *checkouts,
            _ => 0,
        };

        // Folded, the group draws the main checkout alone.
        app.sidebar_state
            .set_sidebar_worktrees(SidebarWorktrees::Grouped);
        assert!(app.read_device_statuses(project_id, false).units() > 0);
        assert_eq!(asked_for(&app), 1);
        answer(&mut app, project_id, &[main]);
        assert!(app.read_device_statuses_shown().is_none());

        app.sidebar_state
            .set_sidebar_worktrees(SidebarWorktrees::Expanded);
        assert!(app.read_device_statuses_shown().is_some());
        assert_eq!(asked_for(&app), 1, "the one that hadn't been read");
        assert!(app.read_device_statuses_shown().is_none(), "being read");
        // One the device can't answer for isn't asked for over and over.
        drop(app.device_statuses_read(project_id, Err("disconnected".into())));
        assert!(app.read_device_statuses_shown().is_none());
    }

    /// Gives the project another checkout like its first.
    fn add_checkout(app: &mut Cagents, path: &str) -> ActiveWorktreeKey {
        let project = &mut app.sidebar_model.projects[0];
        let mut row = project.worktrees[0].clone();
        row.id = crate::model::WorktreeId::new();
        row.path = path.into();
        let key = ActiveWorktreeKey {
            project_id: project.id,
            worktree_id: row.id,
            canonical_path: row.path.clone(),
        };
        project.worktrees.push(row);
        key
    }

    fn asked_for(app: &Cagents, project_id: ProjectId) -> u32 {
        match app.device_ui.statuses.projects.get(&project_id) {
            Some(Read::Asked { checkouts, .. }) => *checkouts,
            _ => 0,
        }
    }

    #[test]
    fn what_a_search_finds_is_read_once_typing_pauses() {
        use crate::settings::SidebarWorktrees;
        let (mut app, project_id) = remote_project_app();
        let main = app.sidebar_model.projects[0].worktrees[0].path.clone();
        add_checkout(&mut app, "/device/other");
        app.sidebar_state
            .set_sidebar_worktrees(SidebarWorktrees::Grouped);
        drop(app.read_device_statuses(project_id, false));
        answer(&mut app, project_id, &[main]);
        assert!(app.read_device_statuses_shown().is_none());

        // Both are on the branch it names.
        for query in ["m", "main"] {
            drop(app.update_sidebar(SidebarAction::SearchChanged(query.into())));
            assert!(app.read_device_statuses_shown().is_none(), "being typed");
        }
        app.device_statuses_search_settled();
        assert!(app.read_device_statuses_shown().is_some());
        assert_eq!(asked_for(&app, project_id), 1, "the one not read yet");
    }

    /// Moves everything a project waits for this much nearer.
    fn pass(app: &mut Cagents, project_id: ProjectId, time: Duration) {
        let statuses = &mut app.device_ui.statuses;
        match statuses.projects.get_mut(&project_id) {
            Some(Read::Asked { at, rests, .. }) => {
                *at -= time;
                if let Some(rests) = rests {
                    *rests -= time;
                }
            }
            Some(Read::Rests { until, .. }) => *until -= time,
            None => {}
        }
        for due in statuses.owed.values_mut().flat_map(HashMap::values_mut) {
            if let Due::After(due) = due {
                *due -= time;
            }
        }
    }

    /// A device that can't be reached is asked once, and one that can read
    /// none of the checkouts for two parts, though others are hidden.
    #[test]
    fn a_failing_device_is_not_asked_over_and_over_for_hidden_checkouts() {
        type Answer = Result<Vec<(PathBuf, StatusSnapshot)>, String>;
        let failures: [(Answer, usize); 2] = [(Err("disconnected".into()), 1), (Ok(Vec::new()), 2)];
        for (failure, requests) in failures {
            let (mut app, project_id) = remote_project_app();
            for index in 1..PART * 4 {
                add_checkout(&mut app, &format!("/device/{index}"));
            }
            let hidden = ActiveWorktreeKey {
                project_id,
                worktree_id: crate::model::WorktreeId::new(),
                canonical_path: "/device/hidden".into(),
            };
            let row = sidebar::test_support::panel_worktree(&hidden, "other");
            app.sidebar_model.projects[0].worktrees.push(row);
            drop(app.update_sidebar(SidebarAction::SearchChanged("main".into())));

            drop(app.read_device_statuses(project_id, false));
            let mut asked = 0;
            while asked_for(&app, project_id) > 0 {
                asked += 1;
                assert!(asked <= requests, "{failure:?}");
                pass(&mut app, project_id, Duration::from_secs(30));
                drop(app.device_statuses_read(project_id, failure.clone()));
                drop(app.read_device_statuses_shown());
            }
            assert_eq!(asked, requests, "{failure:?}");
            let hidden = hidden.canonical_path;
            assert!(
                app.device_ui
                    .statuses
                    .owes_any(project_id, [hidden.as_path()])
            );
        }
    }

    /// A window whose device told of nothing, so that the checkouts it shows
    /// wait, and what its next listing says.
    fn waiting_app() -> (Cagents, ProjectId, crate::device_service::Navigation) {
        use crate::device_service::{Navigation, NavigationWorktree};
        let (mut app, project_id) = remote_project_app();
        let repository = PathBuf::from("/device/repo/.git");
        app.sidebar_model.projects[0].repository = repository.clone();
        let worktrees = (0..PART * 4)
            .map(|index| match index {
                0 => ("repo".into(), "main".into()),
                _ => (format!("b{index}"), format!("b{index}")),
            })
            .map(|(name, branch): (String, String)| NavigationWorktree {
                path: PathBuf::from("/device").join(name),
                branch: Some(format!("refs/heads/{branch}")),
                ..Default::default()
            })
            .collect();
        let navigation = Navigation {
            repository,
            worktrees,
        };
        list(&mut app, project_id, Ok(navigation.clone()));
        for _ in 0..SILENT_PARTS {
            assert_eq!(asked_for(&app, project_id) as usize, PART);
            // As one whose Git hangs.
            if let Some(Read::Asked { at, .. }) =
                app.device_ui.statuses.projects.get_mut(&project_id)
            {
                *at -= Duration::from_secs(60);
            }
            drop(app.device_statuses_read(project_id, Ok(Vec::new())));
            drop(app.read_device_statuses_shown());
        }
        list(&mut app, project_id, Ok(navigation.clone()));
        assert_eq!(asked_for(&app, project_id), 0, "it waits");
        (app, project_id, navigation)
    }

    /// Takes in the device's answer to a listing of the project, as an update
    /// does.
    fn list(
        app: &mut Cagents,
        project_id: ProjectId,
        result: Result<crate::device_service::Navigation, crate::device_service::ReadFailure>,
    ) {
        let generation = app
            .repository_load
            .generations
            .get(&project_id)
            .map_or(1, |generation| generation + 1);
        app.repository_load
            .generations
            .insert(project_id, generation);
        drop(app.device_project_loaded(project_id, generation, result));
        drop(app.read_device_statuses_shown());
    }

    /// Answers until no more is asked for: once for each checkout.
    fn answers_for_all(app: &mut Cagents, project_id: ProjectId) {
        let everything = app.sidebar_model.projects[0]
            .worktrees
            .iter()
            .map(|row| row.path.clone())
            .collect::<Vec<_>>();
        for _ in 0..4 {
            assert_eq!(asked_for(app, project_id) as usize, PART);
            answer(app, project_id, &everything);
            drop(app.read_device_statuses_shown());
        }
        assert_eq!(asked_for(app, project_id), 0);
    }

    #[test]
    fn a_device_that_reconnects_is_asked_at_once_for_what_waited() {
        // It is back whether it lists the project or says that it can't.
        for lists in [true, false] {
            let (mut app, project_id, navigation) = waiting_app();
            app.device_ui.disconnected.insert(project_id);
            if !lists {
                // Its rows aren't drawn until the next listing, which finds
                // the device back already.
                let failure = crate::device_service::ReadFailure::Failed("busy".into());
                list(&mut app, project_id, Err(failure));
            }
            list(&mut app, project_id, Ok(navigation));
            answers_for_all(&mut app, project_id);
        }
    }

    /// The run of a device's daemon with this incarnation.
    fn run(incarnation: &str) -> crate::model::DaemonRun {
        crate::model::DaemonRun::from(crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("host"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new(incarnation),
        })
    }

    /// No listing fails when the device restarts between two of them.
    #[test]
    fn a_device_that_restarted_is_asked_at_once_for_what_waited() {
        let (mut app, project_id, _) = waiting_app();
        let bind = |app: &mut Cagents, id| {
            drop(app.update_notifications(notification_ui::Action::HostDisconnected));
            drop(app.update_notifications(notification_ui::Action::HostBound(run(id))));
            drop(app.read_device_statuses_shown());
        };
        bind(&mut app, "first");
        assert_eq!(asked_for(&app, project_id), 0, "no restart is known of");
        bind(&mut app, "first");
        assert_eq!(asked_for(&app, project_id), 0, "only the connection ended");
        bind(&mut app, "second");
        answers_for_all(&mut app, project_id);
    }

    #[test]
    fn rows_looked_at_in_vain_are_looked_at_again_after_a_change() {
        let (mut app, project_id) = remote_project_app();
        let main = app.sidebar_model.projects[0].worktrees[0].path.clone();
        let other = add_checkout(&mut app, "/device/other").canonical_path;
        app.sidebar_state
            .set_sidebar_worktrees(crate::settings::SidebarWorktrees::Grouped);
        drop(app.read_device_statuses(project_id, false));
        answer(&mut app, project_id, std::slice::from_ref(&main));
        assert!(app.read_device_statuses_shown().is_none());
        assert!(app.device_ui.statuses.looked.is_some());
        app.device_ui.statuses.owe(project_id, [other]);
        assert!(app.read_device_statuses_shown().is_none(), "still hidden");
        app.device_ui.statuses.owe(project_id, [main]);
        assert!(app.read_device_statuses_shown().is_some());
    }

    #[test]
    fn an_active_or_inspected_checkout_counts_as_shown_and_comes_first() {
        use crate::settings::SidebarWorktrees;
        let (mut app, project_id) = remote_project_app();
        let main = app.sidebar_model.projects[0].worktrees[0].path.clone();
        let active = add_checkout(&mut app, "/device/active");
        let inspected = add_checkout(&mut app, "/device/inspected");
        app.sidebar_state
            .set_sidebar_worktrees(SidebarWorktrees::Hidden);
        assert_eq!(app.read_device_statuses(project_id, false).units(), 0);
        assert!(app.read_device_statuses_shown().is_none());

        assert!(app.sidebar_state.sync_active_worktree(
            &app.sidebar_model,
            &sidebar::SidebarFocus::Repository {
                worktree: active.canonical_path.clone(),
            },
        ));
        assert_eq!(app.inspected_device_checkouts(), [active.clone()]);
        assert!(app.read_device_statuses_shown().is_some());
        assert_eq!(asked_for(&app, project_id), 1);

        let shown = |app: &Cagents| {
            let project = app.sidebar_model.project(project_id).unwrap();
            app.shown_device_checkouts(project, std::slice::from_ref(&inspected))
                .map(Path::to_path_buf)
                .collect::<Vec<_>>()
        };
        let inspected = inspected.canonical_path.clone();
        assert_eq!(shown(&app), [inspected.clone()]);
        app.sidebar_state
            .set_sidebar_worktrees(SidebarWorktrees::Expanded);
        assert_eq!(
            shown(&app),
            [
                inspected.clone(),
                main,
                active.canonical_path.clone(),
                inspected
            ]
        );
    }

    #[test]
    fn a_transfer_has_every_checkout_read_and_a_commit_only_its_own() {
        for (kind, read) in [
            (MutationKind::Commit, 1),
            (MutationKind::Stage, 1),
            (MutationKind::Push, 2),
            (MutationKind::Fetch, 2),
            (MutationKind::Pull, 2),
        ] {
            let (mut app, project_id) = remote_project_app();
            let mut other = app.sidebar_model.projects[0].worktrees[0].clone();
            other.id = crate::model::WorktreeId::new();
            other.path = "/device/other".into();
            app.sidebar_model.projects[0].worktrees.push(other.clone());
            let all = next_read(&mut app, project_id);
            assert_eq!(all.len(), 2);
            answer(&mut app, project_id, &all);
            assert!(next_read(&mut app, project_id).is_empty(), "resting");

            let key = ActiveWorktreeKey {
                project_id,
                worktree_id: other.id,
                canonical_path: other.path.clone(),
            };
            app.owe_device_statuses_after(&key, kind);
            assert_eq!(next_read(&mut app, project_id).len(), read, "{kind:?}");
        }
    }

    #[test]
    fn a_device_too_old_to_answer_is_left_alone_for_a_while() {
        let mut state = State::default();
        let (one, other) = (ProjectId::new(), ProjectId::new());
        let start = Instant::now();
        assert!(state.begins(one, false, start));
        state.finished(one, true, start);
        assert!(!state.begins(other, false, start + Duration::from_secs(60)));
        assert!(state.begins(other, true, start + Duration::from_secs(60)));
        assert!(state.begins(one, false, start + OUTDATED_FOR));

        // A wake during an outdated read still honors outdated backoff.
        state.wake(one);
        assert!(!state.finished(one, true, start + OUTDATED_FOR + Duration::from_secs(1)));
        assert!(!state.begins(one, false, start + OUTDATED_FOR + Duration::from_secs(60)));
    }

    #[test]
    fn a_device_too_old_to_answer_is_asked_again_once_it_restarts() {
        let mut state = State::default();
        let project = ProjectId::new();
        let start = Instant::now();
        let soon = start + Duration::from_secs(60);
        state.reached(&run("old"));
        assert!(state.begins(project, false, start));
        state.failed(project, &[]);
        state.finished(project, true, start);
        state.reached(&run("old"));
        assert!(!state.begins(project, false, soon));
        state.reached(&run("updated"));
        assert_eq!(state.owing(soon), [project]);
        assert!(state.begins(project, false, soon));
    }
}
