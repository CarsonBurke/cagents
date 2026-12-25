//! What a new agent starts with where its request doesn't say: the defaults
//! the person set for new chats, never what they only used last, and never
//! either for an agent that another agent starts.

use super::*;
use crate::{
    candidates::{Candidate, FeedbackDelivery},
    host::candidates::{Reviewer, SentFeedback},
    model::ChannelId,
    settings::{AppSettings, StartWith},
};

const COMMENT: &str = "Please simplify this.";

/// What an agent was started with: its model, effort and permission mode.
type Named = (Option<String>, Option<String>, Option<String>);

/// Starts that name nothing but a provider, on a computer where Claude was
/// last used, or is set to start, on a model that skips approvals.
struct Starts {
    host: SharedHost,
    request: Submit,
    project: std::path::PathBuf,
}

impl Starts {
    /// `choose` settles which of them are defaults.
    fn new(choose: impl FnOnce(&mut AppSettings)) -> Self {
        let (host, request, executable) = fixture();
        let path = crate::instance::settings_path().unwrap();
        let mut settings = AppSettings::default();
        settings.set_new_agent_harness(Some(Provider::Claude));
        settings.set_chat_model_preference(
            Provider::Claude,
            Some("opus".into()),
            Some("high".into()),
        );
        settings.set_chat_permission_mode(Provider::Claude, "bypassPermissions");
        choose(&mut settings);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        crate::settings::save(&path, &settings).unwrap();
        Self {
            host,
            request,
            project: executable.parent().unwrap().join("project"),
        }
    }

    fn start(
        &self,
        authority: &Authority,
        key: &str,
        unnamed: Unnamed,
        mode: Option<&str>,
    ) -> Agent {
        let mut request = self.request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = Provider::Claude;
        spec.model = None;
        spec.reasoning_effort = None;
        spec.permission_mode = mode.map(str::to_owned);
        let spec = spec.clone();
        request.idempotency_key = key.into();
        let started = start_new(&self.host, authority, &request, &spec, unnamed).unwrap();
        self.finished(started.accepted.agent.id)
    }

    /// As `cagents agent spawn` starts one in a shell of the person's own.
    fn command_line(&self) -> Agent {
        self.start(&Authority::default(), "command", Unnamed::Chosen, None)
    }

    /// As the phone, or an older command line, does.
    fn phone(&self) -> Agent {
        self.start(&Authority::default(), "phone", Unnamed::Provider, None)
    }

    /// As "New session" does with a comment.
    fn comment(&self) -> Agent {
        let (candidate, channel) = candidate_in_a_channel(&self.host, &self.project);
        let sent = SentFeedback {
            id: uuid::Uuid::new_v4(),
            by: None,
            authority: &Authority::default(),
        };
        self.commented(&candidate, channel, &sent)
    }

    fn commented(
        &self,
        candidate: &Candidate,
        channel: ChannelId,
        sent: &SentFeedback<'_>,
    ) -> Agent {
        let text = candidates::FeedbackText::plain(COMMENT);
        let FeedbackDelivery::Started { agent, .. } =
            candidates::deliver_new(&self.host, candidate, channel, sent, &text, None, None)
                .unwrap()
        else {
            panic!("the comment's agent didn't start");
        };
        self.finished(agent)
    }

    /// The agent an agent running in `acceptEdits` starts.
    fn child(&self) -> Agent {
        let person = Authority::default();
        let parent = self.start(&person, "parent", Unnamed::Chosen, Some("acceptEdits"));
        self.start(
            &agent_authority(&self.host, parent.id),
            "child",
            Unnamed::Chosen,
            None,
        )
    }

    /// The agent an automation saved without a mode starts when it is due.
    fn automation(&self) -> Agent {
        let Destination::New(spec) = &self.request.destination else {
            unreachable!()
        };
        let definition = serde_json::from_value(serde_json::json!({
            "name": "Nightly", "prompt": "Review", "agent": spec,
            "schedule": {"pattern": {"daily": {"hour": 9, "minute": 0}}, "timezone": "UTC"},
            "session_mode": "fresh", "precheck": null,
        }))
        .unwrap();
        let registry = registry(&self.host).unwrap();
        let mut registry = registry.lock().unwrap();
        let identity = crate::automations::DirectoryIdentity {
            device: 1,
            inode: 1,
        };
        let automation = registry
            .create_automation(definition, 100, identity)
            .unwrap();
        let trigger = crate::automations::Trigger::Manual {
            request: uuid::Uuid::new_v4(),
        };
        registry
            .claim_automation(automation.id, 1, None, trigger, None, true, None, 200)
            .unwrap()
            .accepted
            .unwrap()
            .agent
    }

    fn finished(&self, agent: AgentId) -> Agent {
        let registry = registry(&self.host).unwrap();
        let run = registry.lock().unwrap().latest_agent_run(agent).unwrap();
        assert_eq!(settled(&self.host, run.id).state, State::Succeeded);
        registry.lock().unwrap().agent(agent).unwrap()
    }
}

fn named(agent: &Agent) -> Named {
    let spec = &agent.spec;
    (
        spec.model.clone(),
        spec.reasoning_effort.clone(),
        spec.permission_mode.clone(),
    )
}

#[test]
fn what_was_used_last_reaches_no_start_that_leaves_its_mode_out() {
    if isolated("host::agent_execution::tests::new_chat_defaults::what_was_used_last_reaches_no_start_that_leaves_its_mode_out").is_some() {
        return;
    }
    let starts = Starts::new(|_| {});
    // The provider's own configuration decides, as before defaults existed.
    let providers = (None, None, None);
    assert_eq!(named(&starts.command_line()), providers);
    assert_eq!(named(&starts.phone()), providers);
    assert_eq!(named(&starts.comment()), providers);
    assert_eq!(
        named(&starts.child()),
        (None, None, Some("acceptEdits".into()))
    );
}

#[test]
fn a_default_the_person_set_reaches_every_start_of_theirs_and_no_agent_s() {
    if isolated("host::agent_execution::tests::new_chat_defaults::a_default_the_person_set_reaches_every_start_of_theirs_and_no_agent_s").is_some() {
        return;
    }
    // As chosen in the settings of a build that had them hold everywhere.
    let starts = Starts::new(|settings| settings.new_agents.start_with = StartWith::Fixed);
    let mode = Some("bypassPermissions".to_owned());
    let set = (
        Some("opus".to_owned()),
        Some("high".to_owned()),
        mode.clone(),
    );
    let command = starts.command_line();
    assert_eq!(named(&command), set);
    // The phone names the model it shows, so one it leaves out is the
    // provider's own.
    assert_eq!(named(&starts.phone()), (None, None, mode));
    assert_eq!(named(&starts.comment()), set);
    // An automation runs with what it was saved with, so a default set since
    // never frees one nobody is looking at.
    assert_eq!(named(&starts.automation()), (None, None, None));
    // An agent's agent takes that agent's mode, however free the default.
    assert_eq!(
        named(&starts.child()),
        (None, None, Some("acceptEdits".into()))
    );

    // A retry finds its agent, whatever the person has set since.
    let path = crate::instance::settings_path().unwrap();
    let mut settings = crate::settings::load(path.clone()).unwrap();
    settings.make_default_permission_mode(Provider::Claude, "manual");
    crate::settings::save(&path, &settings).unwrap();
    let again = starts.command_line();
    assert_eq!((again.id, named(&again)), (command.id, set));
}

/// An agent's feedback to a new session starts an agent of its own, once, that
/// may do no more than the sender, however free the person's own default.
#[test]
fn an_agents_feedback_starts_one_agent_of_its_own_within_its_mode() {
    if isolated("host::agent_execution::tests::new_chat_defaults::an_agents_feedback_starts_one_agent_of_its_own_within_its_mode").is_some() {
        return;
    }
    let starts = Starts::new(|settings| settings.new_agents.start_with = StartWith::Fixed);
    for mode in ["acceptEdits", "bypassPermissions"] {
        let person = Authority::default();
        let sender = starts.start(&person, mode, Unnamed::Chosen, Some(mode));
        let authority = agent_authority(&starts.host, sender.id);
        let (origin, session) = caller(&starts.host, &authority).unwrap();
        let (Origin::Child { parent }, Some(session)) = (origin.clone(), session) else {
            panic!("{mode} isn't a session here: {origin:?}");
        };
        let by = Some(Reviewer {
            lineage: parent,
            session,
        });
        let sent = SentFeedback {
            id: uuid::Uuid::new_v4(),
            by,
            authority: &authority,
        };
        let (candidate, channel) = candidate_in_a_channel(&starts.host, &starts.project);
        let started = starts.commented(&candidate, channel, &sent);
        assert_eq!(started.origin, origin);
        assert_eq!(named(&started), (None, None, Some(mode.into())));
        assert_eq!(started.spec.target.channel(), Some(channel));

        // A retry finds that agent, and nobody else's does.
        let again = starts.commented(&candidate, channel, &sent);
        assert_eq!(again.id, started.id);
        let previous = |by| {
            candidates::previous_new_feedback(
                &starts.host,
                &candidate,
                by,
                sent.id,
                &candidates::FeedbackText::plain(COMMENT),
                None,
                None,
            )
            .unwrap()
        };
        assert!(matches!(
            previous(by),
            Some(FeedbackDelivery::Started { agent, .. }) if agent == started.id
        ));
        assert_eq!(previous(None), None);
        // Nor does what the timeline says of it now.
        let registry = registry(&starts.host).unwrap();
        let current = |by| {
            candidates::new_feedback(&registry.lock().unwrap(), candidate.id, by, sent.id).unwrap()
        };
        assert_eq!(current(by), previous(by));
        assert_eq!(current(None), None);
    }
}

/// "Make default" in a chat's menu names one choice, and never lets an agent
/// that starts away from the desk skip approvals.
#[test]
fn a_default_made_in_a_chat_that_skips_approvals_reaches_no_start_elsewhere() {
    if isolated("host::agent_execution::tests::new_chat_defaults::a_default_made_in_a_chat_that_skips_approvals_reaches_no_start_elsewhere").is_some() {
        return;
    }
    let starts = Starts::new(|settings| {
        settings.make_default_model(Provider::Claude, Some("opus".into()), None);
        settings.make_default_permission_mode(Provider::Claude, "bypassPermissions");
    });
    let model = (Some("opus".to_owned()), None, None);
    assert_eq!(named(&starts.command_line()), model);
    assert_eq!(named(&starts.phone()), (None, None, None));
    assert_eq!(named(&starts.comment()), model);
    assert_eq!(named(&starts.automation()), (None, None, None));

    // One that asks does reach them.
    let path = crate::instance::settings_path().unwrap();
    let mut settings = crate::settings::load(path.clone()).unwrap();
    settings.make_default_permission_mode(Provider::Claude, "manual");
    crate::settings::save(&path, &settings).unwrap();
    let asked = starts.start(&Authority::default(), "later", Unnamed::Provider, None);
    assert_eq!(named(&asked), (None, None, Some("manual".into())));
}

#[test]
fn settings_that_cant_be_read_start_nothing_that_leaves_its_mode_to_them() {
    if isolated("host::agent_execution::tests::new_chat_defaults::settings_that_cant_be_read_start_nothing_that_leaves_its_mode_to_them").is_some() {
        return;
    }
    let (host, mut request, _) = fixture();
    let path = crate::instance::settings_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "not = [settings").unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.permission_mode = None;
    let refusal = submit(&host, &Authority::default(), request)
        .map_err(String::from)
        .unwrap_err();
    assert!(refusal.contains("couldn't read its settings"), "{refusal}");
}
