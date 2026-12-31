// Submodule of the Registry automation tests; no provider or shell runs.

use super::placement_tests::placement_finish;
use super::*;
use crate::{
    automations::{
        PromptScope, When,
        new_candidates::{self, NewCandidate},
    },
    host::model::automation_candidates::{Card, Given, Place, Watcher},
};

struct Bot {
    registry: Registry,
    directory: tempfile::TempDir,
    id: Uuid,
    now: u64,
}

fn when(schedule: Option<Schedule>) -> When {
    When::NewCandidates {
        scope: PromptScope::Project,
        schedule,
    }
}

impl Bot {
    fn new() -> Self {
        let (mut registry, directory, mut definition) = fixture();
        definition.when = when(None);
        let bot = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let mut bot = Self {
            registry,
            directory,
            id: bot.id,
            now: 200,
        };
        bot.enable(true);
        bot
    }

    fn automation(&self) -> Automation {
        self.registry.automation(self.id).unwrap()
    }

    fn enable(&mut self, enabled: bool) {
        self.now += 1;
        let revision = self.automation().revision;
        self.registry
            .set_event_automation_enabled(self.id, revision, enabled, enabled, self.now)
            .unwrap();
    }

    fn edit(&mut self, change: impl FnOnce(&mut Definition)) {
        self.now += 1;
        let mut automation = self.automation();
        change(&mut automation.definition);
        self.registry
            .edit_automation(
                self.id,
                automation.revision,
                automation.definition,
                self.now,
                test_identity(),
            )
            .unwrap();
    }

    fn watcher(&self) -> Watcher {
        self.registry.candidate_watchers().unwrap().remove(0)
    }

    fn cards(&self, branches: &[&str]) -> Vec<Card> {
        let project = self.automation().definition.agent.target.repository;
        let card = |branch: &&str| Card {
            key: format!("branch:{branch}"),
            pull_request: None,
            began_ms: Some(1),
            place: Place::Listed,
            sessions: Vec::new(),
            candidate: NewCandidate {
                project: project.clone(),
                title: (*branch).into(),
                branch: Some((*branch).into()),
                worktree: None,
                pull_request: None,
                filed_by: None,
            },
        };
        branches.iter().map(card).collect()
    }

    /// Looks at a board of `branches`, and tells what waits for a run, each
    /// with whether it may start one.
    fn look(&mut self, branches: &[&str]) -> Vec<(String, bool)> {
        self.now += 1;
        let cards = self.cards(branches);
        let mut watcher = self.watcher();
        let project = watcher.repository.clone();
        watcher
            .watch
            .cover(std::slice::from_ref(&project), self.now);
        watcher
            .watch
            .look(&project, &cards, &Default::default(), self.now);
        self.registry.keep_candidate_watch(&watcher).unwrap();
        let waiting = watcher.watch.waiting(&project, &cards);
        waiting
            .into_iter()
            .map(|(_, starts, card)| (card.candidate.title.clone(), starts))
            .collect()
    }

    fn claim(&mut self, branches: &[&str]) -> Result<Claimed, String> {
        self.now += 1;
        let watcher = self.watcher();
        let cards = self.cards(branches);
        let given = Given {
            cards: cards
                .iter()
                .map(|card| (watcher.repository.clone(), card.key.clone()))
                .collect(),
            next: None,
        };
        let told: Vec<_> = cards.into_iter().map(|card| card.candidate).collect();
        let trigger = crate::automations::Trigger::Manual {
            request: Uuid::new_v4(),
        };
        self.registry.claim_automation_triggered(
            watcher.id,
            watcher.execution_revision,
            None,
            Started {
                candidates: Some(given),
                ..Started::by(trigger, Some(watcher.trigger))
            },
            None,
            true,
            Some(&new_candidates::input(&told)),
            Some(&new_candidates::source(told.len())),
            true,
            &AccountRoute::Saved,
            self.now,
        )
    }

    fn restart(&mut self) {
        let path = self.directory.path().join("model.sqlite3");
        self.registry = Registry::at(&path).unwrap();
    }
}

fn waits(branches: &[&str]) -> Vec<(String, bool)> {
    let each = branches.iter();
    each.map(|branch| ((*branch).into(), true)).collect()
}

#[test]
fn each_candidate_goes_to_one_run_and_those_that_come_meanwhile_to_the_next() {
    let mut bot = Bot::new();
    assert!(bot.look(&["old"]).is_empty());
    assert_eq!(bot.look(&["old", "a"]), waits(&["a"]));
    let first = bot.claim(&["a"]).unwrap();
    assert_eq!(
        first.firing.trigger_source.as_deref(),
        Some("1 new candidate")
    );
    assert!(bot.watcher().busy);
    assert_eq!(bot.look(&["old", "a", "b"]), waits(&["b"]));
    assert!(bot.claim(&["b"]).unwrap_err().contains("still active"));
    bot.restart();
    assert_eq!(bot.look(&["old", "a", "b", "c"]), waits(&["b", "c"]));
    placement_finish(&mut bot.registry, first, bot.now + 1);
    bot.now += 100;
    assert!(!bot.watcher().busy);
    assert_eq!(bot.look(&["old", "a", "b", "c"]), waits(&["b", "c"]));
    bot.claim(&["b", "c"]).unwrap();
    assert!(bot.look(&["old", "a", "b", "c"]).is_empty());
}

#[test]
fn what_a_run_that_never_started_was_given_stays_new_without_starting_another() {
    let mut bot = Bot::new();
    bot.look(&[]);
    bot.look(&["a"]);
    let claim = bot.claim(&["a"]).unwrap();
    bot.now += 1;
    bot.registry
        .fail_automation_start(claim.firing.id, "Target was replaced".into(), bot.now, None)
        .unwrap();
    assert_eq!(bot.look(&["a"]), [("a".to_owned(), false)]);
    // The next goes with it.
    let both = [("a".to_owned(), false), ("b".to_owned(), true)];
    assert_eq!(bot.look(&["a", "b"]), both);
}

#[test]
fn a_bot_that_is_paused_forgets_what_it_knew() {
    let mut bot = Bot::new();
    bot.look(&[]);
    assert_eq!(bot.look(&["a"]), waits(&["a"]));
    let mut stale = bot.watcher();
    bot.enable(false);
    assert!(bot.registry.candidate_watchers().unwrap().is_empty());
    // A look under way as it was paused keeps nothing.
    stale.watch.next = None;
    bot.registry.keep_candidate_watch(&stale).unwrap();
    bot.enable(true);
    assert!(bot.look(&["a"]).is_empty(), "it was there already");
}

#[test]
fn an_edit_of_when_it_looks_keeps_what_is_new() {
    let mut bot = Bot::new();
    bot.look(&[]);
    assert_eq!(bot.look(&["a"]), waits(&["a"]));
    let daily = Schedule {
        pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
        timezone: "UTC".into(),
    };
    bot.edit(|definition| definition.when = when(Some(daily.clone())));
    bot.enable(true);
    assert_eq!(bot.watcher().schedule, Some(daily));
    assert_eq!(bot.look(&["a"]), waits(&["a"]));
}

#[test]
fn a_trigger_that_is_gone_starts_nothing() {
    let mut bot = Bot::new();
    bot.look(&[]);
    bot.look(&["a"]);
    let watcher = bot.watcher();
    bot.edit(|definition| definition.when = When::External { label: None });
    let trigger = crate::automations::Trigger::Manual {
        request: Uuid::new_v4(),
    };
    let revision = bot.automation().execution_revision;
    let refused = bot.registry.claim_automation_triggered(
        bot.id,
        revision,
        None,
        Started {
            candidates: Some(Given {
                cards: Vec::new(),
                next: None,
            }),
            ..Started::by(trigger, Some(watcher.trigger))
        },
        None,
        true,
        None,
        None,
        false,
        &AccountRoute::Saved,
        bot.now + 1,
    );
    assert!(refused.is_err());
    assert!(bot.registry.candidate_watchers().unwrap().is_empty());
}
