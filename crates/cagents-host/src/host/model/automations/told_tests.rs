// Submodule of the Registry automation tests; no provider or shell runs.
use super::{
    super::told::{Holds, Told},
    *,
};
use crate::{
    agent_execution::{Accepted, State, Update},
    automations::{PromptScope, Trigger},
};

const RULES: &str = "Review the release, then report\n";

/// An automation that goes on in one chat.
struct Kept {
    registry: Registry,
    _directory: tempfile::TempDir,
    id: Uuid,
    now: u64,
}

impl Kept {
    fn new(prompt: &str) -> Self {
        Self::of(prompt, |_| {})
    }

    fn of(prompt: &str, define: impl FnOnce(&mut Definition)) -> Self {
        let (mut registry, directory, mut definition) = fixture();
        definition.prompt = prompt.into();
        definition.session_mode = SessionMode::Reuse;
        definition.reuse_minutes = None;
        define(&mut definition);
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        Self {
            registry,
            _directory: directory,
            id: automation.id,
            now: 200,
        }
    }

    fn claim(&mut self, trigger: Trigger, input: Option<&str>) -> Accepted {
        self.now += 100;
        let automation = self.registry.automation(self.id).unwrap();
        self.registry
            .claim_automation(
                self.id,
                automation.execution_revision,
                None,
                trigger,
                None,
                true,
                input,
                self.now,
            )
            .unwrap()
            .accepted
            .unwrap()
    }

    fn start(&mut self, input: Option<&str>) -> Accepted {
        self.claim(
            Trigger::Manual {
                request: Uuid::new_v4(),
            },
            input,
        )
    }

    fn done(&mut self, accepted: &Accepted) {
        if accepted.agent.session.is_none() {
            bind_fixture_agent(&mut self.registry, &accepted.agent);
        }
        let firing = finish_run(&mut self.registry, &accepted.run, self.now);
        let agent = self.registry.agent(accepted.agent.id).unwrap();
        self.registry
            .finish_automation_release(firing.id, &agent, self.now + 20)
            .unwrap();
    }

    /// Ends the run of `accepted` without its provider having begun it.
    fn cancel(&mut self, accepted: &Accepted) {
        self.registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Finished {
                    state: State::Cancelled,
                    result: Default::default(),
                },
                self.now + 5,
            )
            .unwrap();
        let firing = self
            .registry
            .reconcile_automation_run(accepted.run.id, self.now + 15)
            .unwrap()
            .unwrap();
        let agent = self.registry.agent(accepted.agent.id).unwrap();
        self.registry
            .finish_automation_release(firing.id, &agent, self.now + 20)
            .unwrap();
    }

    fn run(&mut self, input: Option<&str>) -> Accepted {
        let accepted = self.start(input);
        self.done(&accepted);
        accepted
    }

    fn edit(&mut self, prompt: &str) {
        let current = self.registry.automation(self.id).unwrap();
        let mut definition = current.definition;
        definition.prompt = prompt.into();
        self.registry
            .edit_automation(
                self.id,
                current.revision,
                definition,
                self.now + 50,
                test_identity(),
            )
            .unwrap();
    }

    fn told(&self, accepted: &Accepted) -> Option<Told> {
        let agent = self.registry.agent(accepted.agent.id).unwrap();
        self.registry.told_before(&agent, &accepted.run).unwrap()
    }

    fn sent(&self, accepted: &Accepted) -> String {
        self.registry.agent_request(accepted.run.id).unwrap().prompt
    }
}

/// Each run keeps its whole prompt, and knows those of the others by what came
/// with them.
#[test]
fn a_run_knows_which_earlier_messages_hold_its_instructions() {
    let mut kept = Kept::new(RULES);
    let first = kept.start(Some("v1 is out"));
    assert_eq!(kept.told(&first), None, "nothing was said before it");
    kept.done(&first);
    let second = kept.run(None);
    let third = kept.start(Some("v3 is out"));
    assert_eq!(third.agent.id, first.agent.id);
    assert_eq!(
        kept.sent(&third),
        format!("{}\n\nv3 is out", RULES.trim_end())
    );

    let told = kept.told(&third).unwrap();
    assert_eq!(told.input.as_deref(), Some("v3 is out"));
    assert!(!told.changed);
    for earlier in [&first, &second] {
        let sent = kept.sent(earlier);
        assert_eq!(told.holds(&sent), Some(Holds::Same));
        assert_eq!(told.holds(sent.trim_end()), Some(Holds::Same));
    }
    assert_eq!(told.holds(&kept.sent(&third)), None, "it wasn't sent yet");
    assert_eq!(told.holds("Something else"), None);
}

/// Instructions that were changed are others, also once they are changed back.
#[test]
fn changed_instructions_are_told_from_the_earlier_ones() {
    let mut kept = Kept::new(RULES);
    let first = kept.run(None);
    kept.edit("Only report");
    let second = kept.start(None);
    assert_eq!(second.agent.id, first.agent.id);
    let told = kept.told(&second).unwrap();
    assert!(told.changed);
    assert_eq!(told.holds(RULES), Some(Holds::Others));
    kept.done(&second);

    kept.edit(RULES);
    let third = kept.run(None);
    let fourth = kept.start(None);
    for (run, changed) in [(&third, true), (&fourth, false)] {
        let told = kept.told(run).unwrap();
        // Of the third, what the fourth holds was accepted later.
        assert_eq!(told.holds("Only report"), Some(Holds::Others));
        assert_eq!(told.holds(RULES), Some(Holds::Same));
        assert_eq!(told.changed && changed, changed);
    }
}

/// One that never began says nothing of what the chat goes by, though its
/// message is known should it stand there after all.
#[test]
fn a_run_that_never_began_changes_nothing() {
    let mut kept = Kept::new(RULES);
    kept.run(None);
    kept.edit("Only report");
    let unsent = kept.start(None);
    kept.cancel(&unsent);
    kept.edit(RULES);
    let next = kept.start(None);
    let told = kept.told(&next).unwrap();
    assert!(!told.changed);
    assert_eq!(told.holds(RULES), Some(Holds::Same));
    assert_eq!(told.holds("Only report"), Some(Holds::Others));
}

/// Words that two runs were sent for different instructions aren't taken for
/// the ones wanted.
#[test]
fn a_message_that_could_be_either_holds_others() {
    for reports in [
        ["Report\n\nAll of it", "Report"],
        ["Report", "Report\n\nAll of it"],
    ] {
        let mut kept = Kept::new("Look");
        for rules in reports {
            kept.edit(rules);
            kept.run((rules == "Report").then_some("All of it"));
        }
        let next = kept.start(None);
        let told = kept.told(&next).unwrap();
        assert_eq!(told.holds("Report\n\nAll of it"), Some(Holds::Others));
    }
}

/// The history of triggers is cut short, while the chat goes on.
#[test]
fn a_run_whose_trigger_is_forgotten_is_known_by_its_words() {
    let came = |text: &str| {
        let mut prompt = crate::prompt_data::Prompt::for_trigger("A trigger started this run.");
        prompt.data([("text", text.into())]);
        prompt.finish()
    };
    let mut kept = Kept::new(RULES);
    let alone = kept.run(None);
    let triggered = kept.run(Some(&came("v1 is out")));
    kept.edit("Review the release");
    let shorter = kept.run(Some(&came("v2 is out")));
    kept.edit(RULES);
    kept.run(None);
    let next = kept.start(None);
    for forgotten in [&alone, &triggered, &shorter] {
        kept.registry
            .db
            .execute(
                "DELETE FROM automation_firings WHERE run_id=?1",
                [forgotten.run.id.to_string()],
            )
            .unwrap();
    }
    let told = kept.told(&next).unwrap();
    assert!(!told.changed);
    assert_eq!(told.holds(RULES), Some(Holds::Same));
    assert_eq!(told.holds(&kept.sent(&triggered)), Some(Holds::Same));
    assert_eq!(told.holds(&kept.sent(&shorter)), Some(Holds::Others));
    // Nor does one need to be among the runs that are looked at.
    let sent = |rules: &str| format!("{rules}\n\n{}", came("v0 is out"));
    assert_eq!(told.holds(&sent(RULES.trim_end())), Some(Holds::Same));
    for other in [
        "Review the release",
        "Review the release, then report\n\nAll",
    ] {
        assert_eq!(told.holds(&sent(other)), None, "{other:?}");
    }
}

/// The message of a run with other instructions can read otherwise where its
/// provider saved it, so that it was told them stands until a run with these
/// has succeeded.
#[test]
fn instructions_stay_changed_until_a_run_with_the_new_ones_succeeded() {
    let mut kept = Kept::new(RULES);
    kept.run(None);
    kept.edit("/review");
    kept.run(None);
    kept.edit(RULES);
    let unsent = kept.start(None);
    assert!(kept.told(&unsent).unwrap().changed);
    kept.cancel(&unsent);
    let next = kept.start(None);
    assert!(kept.told(&next).unwrap().changed);
    kept.done(&next);
    let last = kept.start(None);
    assert!(!kept.told(&last).unwrap().changed);
}

/// A provider does something with these at each message that has them.
#[test]
fn instructions_that_act_when_sent_are_always_sent() {
    for (prompt, whole) in [
        ("/review the release", true),
        ("\n  /review", true),
        ("Follow @docs/release.md.", true),
        ("Follow (@AGENTS.md)", true),
        ("Ask @reviewer about it.", false),
        ("Look at a/b and me@example.com", false),
        ("Use $release-notes", false),
    ] {
        let mut kept = Kept::new(prompt);
        kept.run(None);
        let next = kept.start(None);
        assert_eq!(kept.told(&next).is_none(), whole, "{prompt:?}");
    }
    // Codex gives a skill again where it is named.
    for (prompt, whole) in [("Use $release-notes", true), ("Read $HOME", false)] {
        let mut kept = Kept::new(prompt);
        kept.run(None);
        let next = kept.start(None);
        let mut agent = kept.registry.agent(next.agent.id).unwrap();
        agent.spec.provider = Provider::Codex;
        let told = kept.registry.told_before(&agent, &next.run).unwrap();
        assert_eq!(told.is_none(), whole, "{prompt:?}");
    }
}

/// Those have their own ways of being told, and a terminal isn't read.
#[test]
fn other_runs_are_told_everything() {
    let mut kept = Kept::of(RULES, |definition| {
        definition.when = When::PermissionPrompt {
            scope: PromptScope::Everywhere,
        };
    });
    let automation = kept.registry.automation(kept.id).unwrap();
    kept.registry
        .set_event_automation_enabled(kept.id, automation.revision, true, true, 150)
        .unwrap();
    let asked = kept.claim(
        Trigger::PermissionPrompts {
            request: Uuid::new_v4(),
            prompts: 1,
        },
        Some("May it?"),
    );
    assert_eq!(kept.told(&asked), None);

    let mut kept = Kept::new(RULES);
    kept.run(None);
    let next = kept.start(None);
    let mut agent = kept.registry.agent(next.agent.id).unwrap();
    agent.spec.surface = Surface::Terminal;
    assert_eq!(kept.registry.told_before(&agent, &next.run).unwrap(), None);
}

/// The same words with other images ask for something else, so only a run whose
/// chat was given its images too is told less.
#[test]
fn instructions_are_the_same_only_with_the_same_images() {
    use crate::chat::attachment_assets as assets;
    assets::with_test_image(|page| {
        let mockup = assets::test_image("mockup");
        let reference = |image: &crate::chat::Attachment| image.reference.clone().unwrap();
        let mut kept = Kept::of(RULES, |definition| {
            definition.bot.images = Some(vec![reference(&page)]);
            definition.settle_images(None);
        });
        let given = |kept: &Kept, accepted: &Accepted| {
            let given = kept.registry.agent_request_attachments(accepted.run.id);
            let given = given.unwrap().into_iter();
            given
                .map(|image| image.reference.unwrap())
                .collect::<Vec<_>>()
        };
        let first = kept.run(None);
        assert_eq!(given(&kept, &first), [reference(&page)]);
        assert!(kept.sent(&first).contains(&reference(&page).token()));
        let second = kept.start(None);
        assert_eq!(given(&kept, &second), [reference(&page)]);
        let told = kept.told(&second).unwrap();
        assert!(!told.changed);
        assert_eq!(told.holds(&kept.sent(&first)), Some(Holds::Same));
        kept.done(&second);

        // Another beside it.
        let saved = kept.registry.automation(kept.id).unwrap();
        let mut definition = saved.definition;
        definition.bot.images = Some(vec![reference(&page), reference(&mockup)]);
        let edited = kept.registry.edit_automation(
            kept.id,
            saved.revision,
            definition,
            kept.now + 50,
            test_identity(),
        );
        assert!(
            edited
                .unwrap()
                .definition
                .prompt
                .contains(&reference(&mockup).token())
        );
        let third = kept.start(None);
        assert_eq!(given(&kept, &third), [reference(&page), reference(&mockup)]);
        assert!(kept.told(&third).unwrap().changed);
        kept.done(&third);

        // What 0.2.27 runs: the words alone.
        kept.registry
            .db
            .execute(
                "UPDATE agent_runs SET request=json_remove(request,'$.attachments') WHERE id=?1",
                [third.run.id.to_string()],
            )
            .unwrap();
        let fourth = kept.start(None);
        let told = kept.told(&fourth).unwrap();
        assert!(told.changed);
        assert_eq!(told.holds(&kept.sent(&third)), Some(Holds::Others));
    });
}

/// 0.2.27 knows nothing of the images: an edit of its leaves them, and so does
/// what it writes of a bot it runs.
#[test]
fn a_version_from_before_images_leaves_them() {
    crate::chat::attachment_assets::with_test_image(|page| {
        let image = page.reference.clone().unwrap();
        let mut kept = Kept::of(RULES, |definition| {
            definition.bot.images = Some(vec![image.clone()]);
            definition.settle_images(None);
        });
        let saved = kept.registry.automation(kept.id).unwrap();
        let mut written = serde_json::to_value(&saved.definition).unwrap();
        written.as_object_mut().unwrap().remove("images").unwrap();
        written["prompt"] = "Review it as the page shows".into();
        let definition: Definition = serde_json::from_value(written).unwrap();
        assert_eq!(definition.bot.images, None);
        let edited = kept
            .registry
            .edit_automation(kept.id, saved.revision, definition, 250, test_identity())
            .unwrap();
        assert_eq!(edited.definition.images(), std::slice::from_ref(&image));
        // Its words dropped the label, which says which image is meant.
        assert_eq!(
            edited.definition.prompt,
            format!("Review it as the page shows {}", image.token())
        );
        let run = kept.start(None);
        let given = kept.registry.agent_request_attachments(run.run.id).unwrap();
        assert_eq!(given.len(), 1);
        assert_eq!(given[0].reference.as_ref(), Some(&image));
        kept.done(&run);

        // It can have the bot follow a saved command, and leaves them there too.
        // Such a bot has none, and what it has is saved as any other's is.
        let command = crate::automations::CommandChoice {
            id: Uuid::new_v4(),
            name: "Review the page".into(),
            revision: None,
            input: None,
            question: None,
        };
        kept.registry
            .db
            .execute(
                "UPDATE automations SET record=json_set(record,'$.definition.command',json(?2)) WHERE id=?1",
                [
                    kept.id.to_string(),
                    serde_json::to_string(&command).unwrap(),
                ],
            )
            .unwrap();
        let stored = kept.registry.automation(kept.id).unwrap();
        assert_eq!(stored.definition.bot.images, None);
        assert_eq!(stored.definition.validate(), Ok(()));
    });
}
