//! What each trigger for new candidates remembers: the work it knew when it
//! was turned on, what appeared since, and which run was given each. It is one
//! record per trigger, so whatever stops the daemon, a candidate was given to
//! the run that says so or is still new.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Registry;
use crate::{
    agent_execution::Origin,
    automations::{
        Automation, Definition, FiringState, Occurrence, PromptScope, Schedule, TriggerId, When,
        new_candidates::NewCandidate,
    },
    candidates::steward::same_pull_request,
    model::TerminalId,
};

/// What one trigger knows of the candidates in the projects it covers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Watch {
    /// When it was turned on. What began before that isn't new.
    since_ms: u64,
    /// The next time of its schedule, once worked out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) next: Option<Occurrence>,
    /// `None` until it first saw which projects are open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    projects: Option<BTreeMap<PathBuf, Project>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Project {
    /// When it began to watch the project, which may have opened later.
    since_ms: u64,
    /// Whether it has read the project once.
    #[serde(default)]
    read: bool,
    #[serde(default)]
    known: BTreeMap<String, Known>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Known {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pull_request: Option<String>,
    seen_ms: u64,
    standing: Standing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Standing {
    /// It was there before, or a run was told of it.
    Known,
    New,
    /// New still, after the run it was given to never started. It doesn't start
    /// another by itself, which would only end the same way.
    Again,
    /// Given to the run of this firing, which may yet not start.
    Given(Uuid),
}

/// One card of a project's board, as far as a trigger goes by it.
#[derive(Debug, Clone)]
pub(crate) struct Card {
    /// What names it within its project.
    pub(crate) key: String,
    /// Its pull request, open or not.
    pub(crate) pull_request: Option<String>,
    /// When its worktree was made or its pull request opened, the later one.
    pub(crate) began_ms: Option<u64>,
    pub(crate) place: Place,
    /// The sessions at work in it, and the one that filed it.
    pub(crate) sessions: Vec<TerminalId>,
    pub(crate) candidate: NewCandidate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// The Candidates list has it.
    Listed,
    Unlisted,
    /// It can't be told now whether the list has it.
    Unread,
    /// Its pull request ended with all there is of it. More work under that
    /// name is other work.
    Over,
}

impl Watch {
    fn new(since_ms: u64) -> Self {
        Self {
            since_ms,
            ..Self::default()
        }
    }

    /// Has it watch exactly `projects`. One that opens later is watched from
    /// then on: what it brings along isn't new.
    pub(crate) fn cover(&mut self, projects: &[PathBuf], now_ms: u64) {
        let since_ms = if self.projects.is_none() {
            self.since_ms
        } else {
            now_ms
        };
        let watched = self.projects.get_or_insert_default();
        watched.retain(|project, _| projects.contains(project));
        for project in projects {
            watched.entry(project.clone()).or_insert_with(|| Project {
                since_ms,
                read: false,
                known: BTreeMap::new(),
            });
        }
    }

    /// Takes in the board of `project` as it is now, whole. `own` are the
    /// sessions of the bot's own runs, whose work never starts it: it would go
    /// on starting itself.
    pub(crate) fn look(
        &mut self,
        project: &Path,
        cards: &[Card],
        own: &BTreeSet<TerminalId>,
        now_ms: u64,
    ) {
        let Some(projects) = &mut self.projects else {
            return;
        };
        let elsewhere: Vec<String> = projects
            .iter()
            .filter(|(other, _)| other.as_path() != project)
            .flat_map(|(_, other)| other.known.values())
            .filter_map(|known| known.pull_request.clone())
            .collect();
        let Some(watched) = projects.get_mut(project) else {
            return;
        };
        let first = !std::mem::replace(&mut watched.read, true);
        let before = std::mem::take(&mut watched.known);
        for card in cards {
            if card.place == Place::Over {
                continue;
            }
            let prior = before.get(&card.key).or_else(|| {
                // A branch checked out twice, or renamed, is known by its
                // pull request.
                let address = card.pull_request.as_deref()?;
                before.values().find(|known| known.is_of(address))
            });
            let known = match prior {
                Some(prior) => Known {
                    pull_request: card
                        .pull_request
                        .clone()
                        .or_else(|| prior.pull_request.clone()),
                    ..prior.clone()
                },
                None => {
                    let old = card.sessions.iter().any(|session| own.contains(session))
                        || first && card.began_ms.is_none_or(|began| began < watched.since_ms)
                        || card.pull_request.as_deref().is_some_and(|address| {
                            elsewhere
                                .iter()
                                .any(|other| same_pull_request(other, address))
                        });
                    let place = match card.place {
                        // It would seem new once it can be read.
                        Place::Unread if old => Place::Listed,
                        place => place,
                    };
                    if place != Place::Listed {
                        continue;
                    }
                    Known {
                        pull_request: card.pull_request.clone(),
                        seen_ms: now_ms,
                        standing: if old { Standing::Known } else { Standing::New },
                    }
                }
            };
            watched.known.insert(card.key.clone(), known);
        }
    }

    /// Which of `cards` in `project` a run would be told of, first seen first,
    /// each with whether it may start one by itself.
    pub(crate) fn waiting<'a>(
        &self,
        project: &Path,
        cards: &'a [Card],
    ) -> Vec<(u64, bool, &'a Card)> {
        let Some(watched) = self
            .projects
            .as_ref()
            .and_then(|projects| projects.get(project))
        else {
            return Vec::new();
        };
        cards
            .iter()
            .filter(|card| card.place == Place::Listed)
            .filter_map(|card| {
                let known = watched.known.get(&card.key)?;
                let starts = match known.standing {
                    Standing::New => true,
                    Standing::Again => false,
                    Standing::Known | Standing::Given(_) => return None,
                };
                Some((known.seen_ms, starts, card))
            })
            .collect()
    }

    fn all(&mut self) -> impl Iterator<Item = &mut Known> {
        self.projects
            .iter_mut()
            .flatten()
            .flat_map(|(_, project)| project.known.values_mut())
    }

    fn give(&mut self, given: &Given, firing: Uuid) {
        self.next.clone_from(&given.next);
        for (project, key) in &given.cards {
            if let Some(known) = self
                .projects
                .as_mut()
                .and_then(|projects| projects.get_mut(project)?.known.get_mut(key))
            {
                known.standing = Standing::Given(firing);
            }
        }
    }

    /// Settles what was given to runs that ended, by what became of them.
    fn settle(&mut self, db: &Connection) -> Result<(), String> {
        let firings: BTreeSet<Uuid> = self
            .all()
            .filter_map(|known| match known.standing {
                Standing::Given(firing) => Some(firing),
                _ => None,
            })
            .collect();
        for firing in firings {
            let standing = match fate(db, firing)? {
                Fate::Open => continue,
                Fate::Told => Standing::Known,
                Fate::NeverStarted => Standing::Again,
            };
            for known in self.all() {
                if known.standing == Standing::Given(firing) {
                    known.standing = standing;
                }
            }
        }
        Ok(())
    }
}

impl Known {
    fn is_of(&self, address: &str) -> bool {
        self.pull_request
            .as_deref()
            .is_some_and(|known| same_pull_request(known, address))
    }
}

enum Fate {
    /// It may still start.
    Open,
    Told,
    NeverStarted,
}

fn fate(db: &Connection, firing: Uuid) -> Result<Fate, String> {
    let record: Option<String> = db
        .prepare_cached("SELECT record FROM automation_firings WHERE id = ?1")
        .and_then(|mut query| {
            query
                .query_row([firing.to_string()], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    // One that left the history ended long ago, and most started.
    let Some(firing) =
        record.and_then(|record| serde_json::from_str::<crate::automations::Firing>(&record).ok())
    else {
        return Ok(Fate::Told);
    };
    Ok(match firing.state {
        _ if firing.started_ms.is_some() => Fate::Told,
        state if state.is_active() => Fate::Open,
        FiringState::Succeeded => Fate::Told,
        _ => Fate::NeverStarted,
    })
}

/// What the claim of a run gives it, kept in the same transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Given {
    /// Each by its project and its key there.
    pub(crate) cards: Vec<(PathBuf, String)>,
    /// When a scheduled trigger looks again.
    pub(crate) next: Option<Occurrence>,
}

/// A trigger for new candidates of a bot that is on.
#[derive(Debug, Clone)]
pub(crate) struct Watcher {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) execution_revision: u64,
    pub(crate) trigger: TriggerId,
    /// Its own project.
    pub(crate) repository: PathBuf,
    pub(crate) scope: PromptScope,
    pub(crate) schedule: Option<Schedule>,
    /// A run of it is still active or interrupted, so candidates wait.
    pub(crate) busy: bool,
    pub(crate) watch: Watch,
}

impl Watcher {
    pub(crate) fn covers(&self, project: &Path) -> bool {
        match self.scope {
            PromptScope::Everywhere => true,
            PromptScope::Project => project == self.repository,
        }
    }
}

type Trigger<'a> = (PromptScope, Option<&'a Schedule>);

fn trigger(when: &When) -> Option<Trigger<'_>> {
    match when {
        When::NewCandidates { scope, schedule } => Some((*scope, schedule.as_ref())),
        _ => None,
    }
}

fn read(db: &Connection, automation: Uuid, id: TriggerId) -> Result<Option<Watch>, String> {
    let record: Option<String> = db
        .prepare_cached(
            "SELECT record FROM automation_candidate_watches
             WHERE automation = ?1 AND starter = ?2",
        )
        .and_then(|mut query| {
            query
                .query_row(params![automation.to_string(), id], |row| row.get(0))
                .optional()
        })
        .map_err(|error| error.to_string())?;
    record
        .map(|record| {
            serde_json::from_str(&record).map_err(|error| {
                format!("What a bot knows of the candidates can't be read: {error}")
            })
        })
        .transpose()
}

fn write(db: &Connection, automation: Uuid, id: TriggerId, watch: &Watch) -> Result<(), String> {
    let record = serde_json::to_string(watch).map_err(|error| error.to_string())?;
    db.prepare_cached(
        "INSERT INTO automation_candidate_watches(automation, starter, record)
             VALUES (?1, ?2, ?3)
         ON CONFLICT(automation, starter) DO UPDATE SET record = excluded.record",
    )
    .and_then(|mut insert| insert.execute(params![automation.to_string(), id, record]))
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Has the triggers of `automation`, which the person just turned on, watch
/// from `now_ms`. One that stopped by itself goes on from where it was, and
/// starts again on what its last run never did.
pub(super) fn arm(
    tx: &Transaction<'_>,
    automation: &Automation,
    now_ms: u64,
) -> Result<(), String> {
    for (id, when) in automation.definition.triggers() {
        if trigger(when).is_none() {
            continue;
        }
        let watch = match read(tx, automation.id, id)? {
            Some(mut watch) => {
                watch.settle(tx)?;
                for known in watch.all() {
                    if known.standing == Standing::Again {
                        known.standing = Standing::New;
                    }
                }
                watch.next = None;
                watch
            }
            None => Watch::new(now_ms),
        };
        write(tx, automation.id, id, &watch)?;
    }
    Ok(())
}

/// Forgets everything `automation` knows, which begins anew once it is turned
/// on again.
pub(super) fn disarm(db: &Connection, automation: Uuid) -> Result<(), String> {
    db.execute(
        "DELETE FROM automation_candidate_watches WHERE automation = ?1",
        [automation.to_string()],
    )
    .map(drop)
    .map_err(|error| error.to_string())
}

/// Has `automation`, edited from `previous`, begin anew with each trigger that
/// now covers something else.
pub(super) fn edited(
    tx: &Transaction<'_>,
    automation: &Automation,
    previous: &Definition,
) -> Result<(), String> {
    let definition = &automation.definition;
    let moved = previous.agent.target.repository != definition.agent.target.repository;
    for (id, when) in previous.triggers() {
        let Some((scope, schedule)) = trigger(when) else {
            continue;
        };
        let now = definition.trigger(id).and_then(trigger);
        match now {
            Some(now) if now == (scope, schedule) && !(moved && scope == PromptScope::Project) => {}
            // Only when it looks changed.
            Some((kept, _)) if kept == scope && !(moved && scope == PromptScope::Project) => {
                if let Some(mut watch) = read(tx, automation.id, id)? {
                    watch.next = None;
                    write(tx, automation.id, id, &watch)?;
                }
            }
            _ => {
                tx.execute(
                    "DELETE FROM automation_candidate_watches
                     WHERE automation = ?1 AND starter = ?2",
                    params![automation.id.to_string(), id],
                )
                .map_err(|error| error.to_string())?;
            }
        }
    }
    Ok(())
}

/// Notes in the transaction that claims `firing` what it is given.
pub(super) fn give(
    tx: &Transaction<'_>,
    automation: Uuid,
    id: TriggerId,
    given: &Given,
    firing: Uuid,
) -> Result<(), String> {
    let mut watch =
        read(tx, automation, id)?.ok_or("The bot no longer watches for new candidates")?;
    watch.give(given, firing);
    write(tx, automation, id, &watch)
}

impl Registry {
    /// Every trigger for new candidates of a bot that is on, with what it
    /// knows as of the runs it had.
    pub(crate) fn candidate_watchers(&self) -> Result<Vec<Watcher>, String> {
        let records: Vec<String> = self
            .db
            .prepare_cached(&format!(
                "SELECT record FROM automations
                 WHERE deleted_ms IS NULL AND enabled = 1 AND {}
                 ORDER BY id",
                super::automations::has_trigger("record", "new_candidates")
            ))
            .and_then(|mut query| {
                query
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        let mut watchers = Vec::new();
        for record in records {
            let Ok(automation) = serde_json::from_str::<Automation>(&record) else {
                continue;
            };
            for (id, when) in automation.definition.triggers() {
                let Some((scope, schedule)) = trigger(when) else {
                    continue;
                };
                // Without a record, a release that doesn't know the trigger
                // turned it on, or it was added to a bot that stayed on.
                let mut watch = read(&self.db, automation.id, id)?
                    .unwrap_or_else(|| Watch::new(automation.updated_ms));
                watch.settle(&self.db)?;
                watchers.push(Watcher {
                    id: automation.id,
                    name: automation.definition.name.clone(),
                    execution_revision: automation.execution_revision,
                    trigger: id,
                    repository: automation.definition.agent.target.repository.clone(),
                    scope,
                    schedule: schedule.cloned(),
                    busy: automation.active_firing.is_some() || automation.blocked.is_some(),
                    watch,
                });
            }
        }
        Ok(watchers)
    }

    /// Keeps what `watcher` now knows, unless its bot was turned off or
    /// changed since it was read.
    pub(crate) fn keep_candidate_watch(&mut self, watcher: &Watcher) -> Result<(), String> {
        let tx = self.db.transaction().map_err(|error| error.to_string())?;
        let current = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automations
                     WHERE id = ?1 AND deleted_ms IS NULL AND enabled = 1
                       AND json_extract(record, '$.execution_revision') = ?2)",
                params![watcher.id.to_string(), watcher.execution_revision],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| error.to_string())?;
        if current {
            write(&tx, watcher.id, watcher.trigger, &watcher.watch)?;
        }
        tx.commit().map_err(|error| error.to_string())
    }

    /// The sessions its runs have had, of those that are still known.
    pub(crate) fn run_sessions(&self, automation: Uuid) -> Result<BTreeSet<TerminalId>, String> {
        let origin = serde_json::to_string(&Origin::Automation { id: automation })
            .map_err(|error| error.to_string())?;
        let sessions: Vec<String> = self
            .db
            .prepare_cached(
                "SELECT session_id FROM agents WHERE origin = ?1 AND session_id IS NOT NULL",
            )
            .and_then(|mut query| {
                query
                    .query_map([origin], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(|error| error.to_string())?;
        Ok(sessions
            .iter()
            .filter_map(|session| session.parse().ok())
            .collect())
    }
}

#[cfg(test)]
mod tests;
