// Submodule of the Registry automation tests; no provider or shell runs.
use super::*;
use crate::{
    agent_execution::{Accepted, HostedSession},
    automations::{PromptScope, Trigger, When},
    chat::instructions,
};

const INPUT: &str = "## Session\nWhat is asked";

fn answering(registry: &mut Registry, mut definition: Definition) -> Automation {
    definition.when = When::PermissionPrompt {
        scope: PromptScope::Everywhere,
    };
    definition.agent.provider = Provider::Claude;
    definition.agent.permission_mode = Some(crate::agent::claude::READ_ONLY.into());
    definition.session_mode = SessionMode::Reuse;
    definition.reuse_minutes = None;
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    registry
        .set_event_automation_enabled(automation.id, automation.revision, true, true, 150)
        .unwrap()
}

fn claim(registry: &mut Registry, id: Uuid, now: u64) -> Accepted {
    claim_for(registry, id, INPUT, now)
}

/// Claims a run that decides `input`.
fn claim_for(registry: &mut Registry, id: Uuid, input: &str, now: u64) -> Accepted {
    let automation = registry.automation(id).unwrap();
    registry
        .claim_automation(
            id,
            automation.execution_revision,
            None,
            Trigger::PermissionPrompts {
                request: Uuid::new_v4(),
                prompts: 1,
            },
            None,
            false,
            Some(input),
            now,
        )
        .unwrap()
        .accepted
        .unwrap()
}

/// Has the chat of `accepted` started, `with` what the dispatch gives it or as
/// a version before it would, and its run done.
fn answer(registry: &mut Registry, accepted: &Accepted, with: bool, now: u64) {
    if accepted.agent.session.is_none() {
        let agent = bind_fixture_agent(registry, &accepted.agent);
        if with && let Some(text) = registry.agent_standing_instructions(agent.id).unwrap() {
            let Some(HostedSession::Chat(session)) = agent.session.clone() else {
                panic!("it has a chat");
            };
            let mut told = session.clone();
            told.launch
                .recipe
                .arguments
                .extend(instructions::launch_arguments(Provider::Claude, &text).unwrap());
            registry
                .bind_agent(
                    agent.id,
                    Some(&HostedSession::Chat(session)),
                    HostedSession::Chat(told),
                )
                .unwrap();
        }
    }
    let firing = finish_run(registry, &accepted.run, now);
    let agent = registry.agent(accepted.agent.id).unwrap();
    registry
        .finish_automation_release(firing.id, &agent, now + 20)
        .unwrap();
}

/// Ends the chats that have waited long enough, as the broker does before each
/// run. Whether there was one.
fn retire(registry: &mut Registry) -> bool {
    let (expired, _) = registry
        .expired_reuse_agents(None, 0, &|_| LiveChat::default())
        .unwrap();
    for (automation, run) in &expired {
        registry
            .release_expired_reuse(*automation, run.agent)
            .unwrap();
    }
    !expired.is_empty()
}

/// The message of a run.
fn sent(registry: &Registry, accepted: &Accepted) -> String {
    registry.agent_request(accepted.run.id).unwrap().prompt
}

/// Has the person change what the automation is told.
fn edit(registry: &mut Registry, id: Uuid, prompt: &str, now: u64) {
    let current = registry.automation(id).unwrap();
    let mut edited = current.definition.clone();
    edited.prompt = prompt.into();
    let edited = registry
        .edit_automation(id, current.revision, edited, now, test_identity())
        .unwrap();
    if !edited.enabled {
        registry
            .set_event_automation_enabled(id, edited.revision, true, true, now + 5)
            .unwrap();
    }
}

/// That the chat of `accepted` is the person's now, and has no more runs.
fn assert_given_away(registry: &Registry, accepted: &Accepted) {
    let agent = registry.agent(accepted.agent.id).unwrap();
    assert!(registry.automation_chat_detached(agent.id).unwrap());
    assert!(registry.agent_is_interactive(agent.id).unwrap());
    assert!(!registry.automation_keeps_chat(&agent).unwrap());
    assert!(!agent.closed);
}

/// The bot's instructions go in the launch of a chat, and its messages hold
/// what is asked alone.
#[test]
fn a_chat_that_answers_prompts_is_told_the_rules_once() {
    let (mut registry, _directory, definition) = fixture();
    let rules = definition.prompt.clone();
    let automation = answering(&mut registry, definition);
    let first = claim(&mut registry, automation.id, 200);
    assert_eq!(sent(&registry, &first), INPUT);
    assert_eq!(
        registry
            .agent_standing_instructions(first.agent.id)
            .unwrap()
            .as_deref(),
        Some(rules.as_str())
    );
    answer(&mut registry, &first, true, 205);
    for now in [300, 400] {
        assert!(!retire(&mut registry));
        let next = claim(&mut registry, automation.id, now);
        assert_eq!(next.agent.id, first.agent.id);
        assert_eq!(sent(&registry, &next), INPUT);
        // It is what its launch gives it that says so, at every start.
        let Some(HostedSession::Chat(session)) = &next.agent.session else {
            panic!("it has a chat");
        };
        assert_eq!(
            instructions::of(&session.launch).as_deref(),
            Some(rules.as_str())
        );
        answer(&mut registry, &next, true, now + 5);
    }
}

/// What the person changed holds from the next prompt on, in a new chat: one
/// under way would go on by what it was started with.
#[test]
fn an_edit_starts_a_chat_with_the_rules_as_they_are_now() {
    let (mut registry, _directory, definition) = fixture();
    let automation = answering(&mut registry, definition);
    let first = claim(&mut registry, automation.id, 200);
    answer(&mut registry, &first, true, 205);

    edit(&mut registry, automation.id, "Refuse every push", 300);
    retire(&mut registry);
    let next = claim(&mut registry, automation.id, 400);
    assert_ne!(next.agent.id, first.agent.id);
    assert_eq!(sent(&registry, &next), INPUT);
    assert_eq!(
        registry
            .agent_standing_instructions(next.agent.id)
            .unwrap()
            .unwrap(),
        "Refuse every push"
    );
}

/// One an earlier version started has none in its launch, whatever its record
/// says. It ends before the next run, and until it can be ended it is told all
/// in each message.
#[test]
fn a_chat_started_without_the_rules_is_told_them_until_it_is_replaced() {
    let (mut registry, _directory, definition) = fixture();
    let rules = definition.prompt.clone();
    let automation = answering(&mut registry, definition);
    let first = claim(&mut registry, automation.id, 200);
    answer(&mut registry, &first, false, 205);

    let kept = claim(&mut registry, automation.id, 300);
    assert_eq!(kept.agent.id, first.agent.id);
    assert_eq!(sent(&registry, &kept), format!("{rules}\n\n{INPUT}"));
    answer(&mut registry, &kept, false, 305);

    assert!(retire(&mut registry));
    let next = claim(&mut registry, automation.id, 400);
    assert_ne!(next.agent.id, first.agent.id);
    assert_eq!(sent(&registry, &next), INPUT);
}

/// Rules no launch can hold are said in each message, and their chat is kept.
#[test]
fn rules_too_long_for_a_launch_are_said_in_the_messages() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.prompt = "Judge. ".repeat(instructions::MAX_BYTES / 7 + 2);
    let automation = answering(&mut registry, definition);
    let mut agent = None;
    for now in [200, 300] {
        assert!(!retire(&mut registry));
        let accepted = claim(&mut registry, automation.id, now);
        assert!(sent(&registry, &accepted).starts_with("Judge. "));
        assert!(sent(&registry, &accepted).ends_with(&format!("Judge.\n\n{INPUT}")));
        assert_eq!(
            registry
                .agent_standing_instructions(accepted.agent.id)
                .unwrap(),
            None
        );
        assert_eq!(*agent.get_or_insert(accepted.agent.id), accepted.agent.id);
        answer(&mut registry, &accepted, true, now + 5);
    }
}

/// A person's use keeps a chat for its automation, but not past an edit: it was
/// started with the old instructions, which no message outranks.
#[test]
fn an_edit_leaves_a_chat_a_person_used_to_them() {
    let (mut registry, _directory, definition) = fixture();
    let automation = answering(&mut registry, definition);
    let first = claim(&mut registry, automation.id, 200);
    answer(&mut registry, &first, true, 205);
    registry
        .note_person_use(first.agent.id, &before_use(), 250)
        .unwrap();
    let used = claim(&mut registry, automation.id, 260);
    assert_eq!(used.agent.id, first.agent.id);
    assert_eq!(sent(&registry, &used), INPUT);
    answer(&mut registry, &used, true, 265);
    registry
        .note_person_use(first.agent.id, &before_use(), 270)
        .unwrap();

    edit(&mut registry, automation.id, "Refuse every push", 300);
    let left = registry.automation(automation.id).unwrap();
    let agent = registry.agent(first.agent.id).unwrap();
    assert!(registry.run_leaves_chat(&left, &agent).unwrap());
    let next = claim(&mut registry, automation.id, 400);
    assert_ne!(next.agent.id, first.agent.id);
    assert_eq!(sent(&registry, &next), INPUT);
    assert_eq!(
        registry
            .agent_standing_instructions(next.agent.id)
            .unwrap()
            .unwrap(),
        "Refuse every push"
    );
    assert_given_away(&registry, &first);
}

/// A chat whose provider couldn't be stopped in time has no run under the old
/// instructions either.
#[test]
fn an_edit_leaves_a_chat_that_could_not_be_ended() {
    let (mut registry, _directory, definition) = fixture();
    let automation = answering(&mut registry, definition);
    let first = claim(&mut registry, automation.id, 200);
    answer(&mut registry, &first, true, 205);

    edit(&mut registry, automation.id, "Refuse every push", 300);
    let (expired, _) = registry
        .expired_reuse_agents(None, 0, &|_| LiveChat::default())
        .unwrap();
    assert_eq!(expired.len(), 1, "it is to be ended first");
    let next = claim(&mut registry, automation.id, 400);
    assert_ne!(next.agent.id, first.agent.id);
    assert_eq!(sent(&registry, &next), INPUT);
    assert_given_away(&registry, &first);
}

/// Nor do rules too long for a launch follow others in the same chat.
#[test]
fn an_edit_to_rules_too_long_for_a_launch_starts_a_chat() {
    let (mut registry, _directory, definition) = fixture();
    let automation = answering(&mut registry, definition);
    let first = claim(&mut registry, automation.id, 200);
    answer(&mut registry, &first, true, 205);

    let long = "Refuse. ".repeat(instructions::MAX_BYTES / 8 + 2);
    edit(&mut registry, automation.id, &long, 300);
    let (expired, _) = registry
        .expired_reuse_agents(None, 0, &|_| LiveChat::default())
        .unwrap();
    assert_eq!(expired.len(), 1, "it is to be ended first");
    let next = claim(&mut registry, automation.id, 400);
    assert_ne!(next.agent.id, first.agent.id);
    assert!(sent(&registry, &next).starts_with("Refuse. "));
    assert!(sent(&registry, &next).ends_with(&format!("Refuse.\n\n{INPUT}")));
    assert_given_away(&registry, &first);
    answer(&mut registry, &next, true, 405);
    // That one was told nothing else, so it goes on.
    assert!(!retire(&mut registry));
    assert_eq!(
        claim(&mut registry, automation.id, 500).agent.id,
        next.agent.id
    );
}

/// Where no account can take a new chat, the prompt is the person's to answer.
/// It isn't judged by the instructions from before the edit.
#[test]
fn a_prompt_waits_for_the_person_when_no_new_chat_can_start() {
    let (mut registry, _directory, definition) = fixture();
    let automation = answering(&mut registry, definition);
    let first = claim(&mut registry, automation.id, 200);
    answer(&mut registry, &first, true, 205);
    edit(&mut registry, automation.id, "Refuse every push", 300);

    let current = registry.automation(automation.id).unwrap();
    let refusal = "Every account is at its limit";
    let claimed = registry
        .claim_automation_routed(
            current.id,
            current.execution_revision,
            None,
            Trigger::PermissionPrompts {
                request: Uuid::new_v4(),
                prompts: 1,
            },
            None,
            false,
            Some(INPUT),
            &AccountRoute::Wait {
                wait: AccountWait {
                    why: refusal.into(),
                    sign_in: None,
                },
                refusal: refusal.into(),
            },
            400,
        )
        .unwrap();
    assert!(claimed.accepted.is_none());
    assert_eq!(claimed.firing.state, FiringState::Failed);
    assert_eq!(claimed.firing.diagnostic.as_deref(), Some(refusal));
    assert_given_away(&registry, &first);
}

/// Its chat is called by the bot and what was asked, in every listing, and so
/// is the channel made for it: the frame's first line names only a session.
#[test]
fn a_chat_that_answers_a_permission_request_says_what_was_asked() {
    use crate::agent_execution::mailbox::{Party, permission_frame};
    let (mut registry, _directory, definition) = fixture();
    let automation = answering(&mut registry, definition);
    let name = automation.definition.name.clone();
    let asks = Party {
        lineage: None,
        session: Some(crate::model::TerminalId::new()),
        title: Some("Fix login bug".into()),
        device: None,
    };
    let request = permission_frame(&asks, "rm -rf build; make", "- Folder: /work");
    let accepted = claim_for(&mut registry, automation.id, &request, 200);
    let called = format!("{name} · rm -rf build; make");
    let agent = bind_fixture_agent(&mut registry, &accepted.agent);
    assert_eq!(
        registry.agent_labels().unwrap(),
        [(agent.id, called.clone())]
    );
    let session = agent.session.as_ref().unwrap().id();
    assert_eq!(
        registry.saved_names(session).unwrap().name(None),
        Some(called.clone())
    );
    let crate::agent_execution::Placement::Channel(channel) = agent.placement else {
        panic!("placed nowhere, it gets a channel: {:?}", agent.placement);
    };
    let title: String = registry
        .db
        .query_row(
            "SELECT title FROM channels WHERE id = ?1",
            [channel.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(title, called);
}
