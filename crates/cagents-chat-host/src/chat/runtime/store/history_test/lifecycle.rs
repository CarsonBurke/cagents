//! Tracked wire traces through the adapter and Store. An Actor callback and a
//! registry commit are separate contracts, exercised by their own fixtures.
mod acp;
mod claude;
mod codex;
mod omp;

use super::HistoryHarness;
use crate::{
    agent::Provider,
    agent_execution::ProviderEvent,
    chat::{
        Command, Event, ItemContent, Launch, Phase, PromptMode, Role,
        protocol::{self, Adapter, Step},
    },
    model::{LaunchRecipe, RunId},
    notifications::Kind,
};
use serde_json::Value;
use std::path::Path;

const SESSION: &str = "00000000-0000-4000-8000-000000000001";
const FIRST_PROMPT: &str = "Check the result";
const FIRST_ANSWER: &str = "Hello";

struct Replay {
    adapter: Box<dyn Adapter>,
    stored: HistoryHarness,
    execution: Vec<(RunId, ProviderEvent)>,
}

impl Replay {
    fn new(provider: Provider, directory: &Path, session: Option<&str>) -> Self {
        let path = directory.to_str().expect("private fixture path").to_owned();
        let launch = Launch {
            provider,
            recipe: LaunchRecipe {
                // These tests feed wire frames in process and never execute a provider.
                program: directory.join("fixture-provider").display().to_string(),
                arguments: Vec::new(),
                working_directory: directory.to_owned(),
                environment: [
                    ("HOME".into(), path.clone()),
                    ("PATH".into(), path.clone()),
                    ("CODEX_HOME".into(), path),
                ]
                .into(),
                unset_environment: Default::default(),
            },
            session_id: session.map(str::to_owned),
            draft_model: None,
        };
        let (_, adapter) = match (provider, session.is_some()) {
            (Provider::Claude, true) => protocol::create_history(&launch),
            // Exercise resume with a private endpoint, with no socket bound
            // and no provider process in this in-process replay.
            (Provider::Codex, true) => {
                protocol::codex::create_with_listener(&launch, directory.join("codex.sock"))
            }
            _ => protocol::create(&launch),
        }
        .unwrap();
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

        // The first question and answer are the same across providers.
        // Provider-specific tool, thought and follow-up rows still match
        // their own saved history under the full Store comparison above.
        let items = self.stored.items();
        let conversation = items.iter().filter_map(|item| match &item.content {
            ItemContent::Text {
                text,
                thinking: false,
                phase: Phase::Final,
            } if matches!(item.role, Role::User | Role::Assistant) => {
                Some((item.role, text.as_str()))
            }
            _ => None,
        });
        assert_eq!(
            conversation.take(2).collect::<Vec<_>>(),
            [(Role::User, FIRST_PROMPT), (Role::Assistant, FIRST_ANSWER)]
        );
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
