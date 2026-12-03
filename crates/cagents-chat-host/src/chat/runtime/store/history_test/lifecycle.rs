//! Tracked wire traces through the adapter and Store. An Actor callback and a
//! registry commit are separate contracts, exercised by their own fixtures.
mod acp;
mod omp;

use super::HistoryHarness;
use crate::{
    agent::Provider,
    agent_execution::ProviderEvent,
    chat::{
        Command, Event, Launch, PromptMode,
        protocol::{self, Adapter, Step},
    },
    model::{LaunchRecipe, RunId},
    notifications::Kind,
};
use serde_json::Value;
use std::path::Path;

const SESSION: &str = "00000000-0000-4000-8000-000000000001";

struct Replay {
    adapter: Box<dyn Adapter>,
    stored: HistoryHarness,
    execution: Vec<(RunId, ProviderEvent)>,
}

impl Replay {
    fn new(provider: Provider, directory: &Path, saved: bool) -> Self {
        let path = directory.to_str().expect("private fixture path").to_owned();
        let launch = Launch {
            provider,
            recipe: LaunchRecipe {
                // These tests feed wire frames in process and never execute a provider.
                program: directory.join("fixture-provider").display().to_string(),
                arguments: Vec::new(),
                working_directory: directory.to_owned(),
                environment: [("HOME".into(), path.clone()), ("PATH".into(), path)].into(),
                unset_environment: Default::default(),
            },
            session_id: saved.then(|| SESSION.to_owned()),
            draft_model: None,
        };
        let (_, adapter) = protocol::create(&launch).unwrap();
        Self {
            adapter,
            stored: HistoryHarness::default(),
            execution: Vec::new(),
        }
    }

    fn initialize(&mut self) -> Vec<Value> {
        let step = self.adapter.initialize().unwrap();
        self.apply(step)
    }

    fn receive(&mut self, frame: Value) -> Vec<Value> {
        let step = self.adapter.receive(frame).unwrap();
        self.apply(step)
    }

    fn apply(&mut self, mut step: Step) -> Vec<Value> {
        self.execution
            .extend(step.events.iter().filter_map(|event| match event {
                Event::Execution { run, event } if *event != ProviderEvent::Scope => {
                    Some((*run, event.clone()))
                }
                _ => None,
            }));
        let writes = std::mem::take(&mut step.writes);
        self.stored.apply_step(step);
        writes
    }

    fn start_run(&mut self, run: RunId, text: &str) -> Vec<Value> {
        let step = self
            .adapter
            .command_for_run(run, prompt(text, PromptMode::Send))
            .unwrap();
        self.apply(step)
    }

    fn assert_execution_finished(&self, run: RunId, key: &str) {
        assert_eq!(
            self.execution,
            [
                (run, ProviderEvent::Started { key: key.into() }),
                (run, ProviderEvent::Settled),
                (
                    run,
                    ProviderEvent::Finished {
                        outcome: Kind::Succeeded
                    }
                ),
            ]
        );
    }

    fn assert_success(&mut self, run: RunId, key: String, saved: &mut Self) {
        self.assert_execution_finished(run, &key);
        assert!(
            saved.execution.is_empty(),
            "saved playback cannot own a tracked run"
        );
        assert!(!self.stored.busy);
        assert!(!saved.stored.busy);
        self.stored.assert_matches(&mut saved.stored);
    }
}

fn prompt(text: &str, mode: PromptMode) -> Command {
    Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode,
    }
}

fn request<'a>(writes: &'a [Value], field: &str, name: &str) -> &'a Value {
    let mut matches = writes.iter().filter(|frame| frame[field] == name);
    let request = matches
        .next()
        .unwrap_or_else(|| panic!("missing {name} in {writes:?}"));
    assert!(matches.next().is_none(), "duplicate {name} in {writes:?}");
    request
}
