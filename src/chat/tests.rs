/// A device that isn't connected fails a start as unreached, naming
/// the device's absence.
#[test]
fn an_unconnected_device_fails_a_start_as_unreached() {
    let away = crate::device::DeviceUnavailable(crate::device::DeviceKey::Device(
        "6affbec6-604a-4dab-a8fe-ec78ba8ab341".parse().unwrap(),
    ));
    let failure = super::StartFailure::from(away);
    assert_eq!(failure.message, away.to_string());
    assert_eq!(failure.recovery, super::Recovery::Unreached);
}

/// Only a reason the person can't act on keeps fast mode from being
/// turned on, and each says why in words rather than the provider's code.
#[test]
fn fast_mode_explains_only_what_keeps_it_off() {
    let mode = |reason: Option<&str>| FastMode {
        state: FastModeState::Off,
        disabled_reason: reason.map(Into::into),
    };
    for opt_in in [None, Some("preference"), Some("sdk_opt_in_required")] {
        assert!(mode(opt_in).changeable(), "{opt_in:?}");
        assert_eq!(mode(opt_in).unavailable_reason(), None, "{opt_in:?}");
    }
    for (reason, said) in [
        (
            "unsupported_model",
            "Fast mode is unavailable for the selected model.",
        ),
        ("org_disabled", "Fast mode is disabled by the organization."),
        (
            "subscription",
            "Fast mode is unavailable on this account's plan.",
        ),
        ("Rate limited until noon", "Rate limited until noon"),
        (
            "other",
            "The provider has disabled fast mode for this chat.",
        ),
    ] {
        assert!(!mode(Some(reason)).changeable(), "{reason}");
        assert_eq!(
            mode(Some(reason)).unavailable_reason().as_deref(),
            Some(said)
        );
    }
}

/// A short form saved by a version that ended a cut one in an ellipsis, and
/// left the marks of bold text in, is read without either.
#[test]
fn a_saved_short_form_reads_as_one_made_now() {
    let saved: super::OpeningTitle =
        serde_json::from_str(r#"{"Prompt":"Work out why the **first** paint…"}"#).unwrap();
    assert_eq!(saved.text(), "Work out why the first paint");
    let whole = super::OpeningTitle::Prompt("Tidy the settings loader".into());
    assert_eq!(whole.text(), "Tidy the settings loader");
}

/// A conversation is never named by the prompt cagents sent to carry
/// on after an update, even while only a provisional name stands.
#[cfg(feature = "host")]
#[test]
fn the_prompt_cagents_sent_never_names_its_conversation() {
    assert_eq!(super::OpeningTitle::from_text(CONTINUE_AFTER_UPDATE), None);
    assert!(super::OpeningTitle::from_text("Tidy the settings loader").is_some());
}

#[cfg(feature = "host")]
#[test]
fn a_better_user_prompt_replaces_an_automatic_conversation_placeholder() {
    use super::{Item, ItemContent, OpeningTitle, Role};

    let mut current = Some(OpeningTitle::Conversation);
    let prompt = Item {
        id: "fixture".into(),
        role: Role::User,
        content: ItemContent::Text {
            text: "[Image 86] status?".into(),
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    };
    OpeningTitle::observe(&mut current, &prompt);
    assert_eq!(current, Some(OpeningTitle::Prompt("status?".into())));
}

#[test]
fn a_goal_whose_words_were_lost_names_no_chat() {
    use super::{Item, ItemContent, OpeningTitle, Role};

    let asks = |text: &str| Item {
        id: "fixture".into(),
        role: Role::User,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    };
    let mut current = None;
    OpeningTitle::observe(&mut current, &asks(crate::agent::codex::LONG_GOAL));
    assert_eq!(current, None);
    OpeningTitle::observe(&mut current, &asks("Tidy the settings loader"));
    assert_eq!(current, OpeningTitle::from_text("Tidy the settings loader"));
}

/// The prompt that carries a conversation on under another account reads as
/// the line it opens with. What it says of ended commands is for the agent.
#[test]
#[cfg(feature = "host")]
fn a_move_to_another_account_reads_as_the_line_it_opens_with() {
    use super::{
        CARRY_ON, CONTINUE_AFTER_UPDATE, CONTINUE_ELSEWHERE, CONTINUE_ON_ACCOUNT,
        CONTINUE_SIGNED_OUT, DeliveryKind, Item, ItemContent, Phase, Role, continue_on_account,
        internal_prompt,
    };
    let item = |text: &str| Item {
        id: "prompt".into(),
        role: Role::User,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: Phase::default(),
        },
        started_at: None,
        at: None,
    };
    for (why, notice) in [
        (
            CONTINUE_ON_ACCOUNT,
            "Continued on Work. Personal is out until Tuesday.",
        ),
        (
            CONTINUE_SIGNED_OUT,
            "Continued on Work. Personal is signed out.",
        ),
        (
            CONTINUE_ELSEWHERE,
            "Continued on Work. Personal had no capacity for the model.",
        ),
    ] {
        for ended in 0..3 {
            let sent = continue_on_account(notice, why, ended);
            assert_eq!(sent.contains("in the background"), ended > 0);
            let Some(ItemContent::Delivery {
                kind,
                summary,
                body,
                ..
            }) = internal_prompt(&item(&sent))
            else {
                panic!("{sent:?} reads as the person's message");
            };
            assert_eq!(kind, DeliveryKind::Notice);
            assert_eq!(summary, notice);
            assert!(body.starts_with(why));
            assert_eq!(super::OpeningTitle::from_text(&sent), None);
            // With more after it, somebody else wrote some of it.
            let more = format!("{sent}\n\nNow the tests.");
            assert_eq!(internal_prompt(&item(&more)), None);
            assert_eq!(super::OpeningTitle::from_text(&more), None);
        }
    }
    for other in [
        format!("Two\nlines\n\n{CONTINUE_ON_ACCOUNT}"),
        format!("What does this mean?\n\n> {CONTINUE_ON_ACCOUNT}"),
        format!("What does this mean?\n\n{CONTINUE_ON_ACCOUNT}"),
        CONTINUE_ON_ACCOUNT.to_owned(),
    ] {
        assert_eq!(internal_prompt(&item(&other)), None, "{other:?}");
    }
    // An encoded read is searched for one sentence before it is opened.
    assert!(CONTINUE_AFTER_UPDATE.contains(CARRY_ON));
    assert!(CONTINUE_ON_ACCOUNT.contains(CARRY_ON));
    assert!(CONTINUE_SIGNED_OUT.contains(CARRY_ON));
    assert!(super::CONTINUE_PAST_LIMIT.contains(CARRY_ON));
    // A provider's own queue has messages refused after the stop.
    let asked_before = super::CONTINUE_PAST_LIMIT
        .strip_suffix(super::ANSWER_THOSE_ABOVE)
        .unwrap();
    assert!(CONTINUE_ON_ACCOUNT.ends_with(super::ANSWER_THOSE_ABOVE));
    for asked in [super::CONTINUE_PAST_LIMIT, asked_before] {
        assert!(matches!(
            internal_prompt(&item(asked)),
            Some(ItemContent::Delivery { summary, .. })
                if summary == super::CONTINUED_PAST_LIMIT_NOTICE
        ));
    }
    assert!(super::CONTINUE_AFTER_CUT.contains(CARRY_ON));
    assert!(matches!(
        internal_prompt(&item(super::CONTINUE_AFTER_CUT)),
        Some(ItemContent::Delivery { summary, .. })
            if summary == super::CONTINUED_AFTER_CUT_NOTICE
    ));
}

/// The reader sees that cagents did it, when and how many times, and not the
/// words meant for the agent.
#[test]
#[cfg(feature = "host")]
fn going_on_after_a_cut_says_that_nobody_asked_for_it() {
    use super::{
        CARRY_ON, CUT_OFF_NOTICE, Item, ItemContent, Phase, Role, continue_after_cut,
        internal_prompt, stop_explained_by,
    };
    for went_down in [false, true] {
        let cut = crate::agent_execution::CutOff {
            times: 2,
            went_on_ms: None,
            went_down,
        };
        let text = continue_after_cut("15:03 on 24 December", &cut);
        assert!(text.contains(CARRY_ON));
        assert_eq!(text.contains("went down"), went_down);
        let more = format!("{text}\n\nNow the tests.");
        assert_eq!(super::prompt_end(&more), Some(text.len()));
        let asked = Item {
            id: "prompt".into(),
            role: Role::User,
            content: ItemContent::Text {
                text,
                thinking: false,
                phase: Phase::default(),
            },
            started_at: None,
            at: None,
        };
        let Some(ItemContent::Delivery { summary, .. }) = internal_prompt(&asked) else {
            panic!("it reads as the person's own message");
        };
        assert_eq!(
            summary,
            "Carried on after being cut off. cagents did this by itself at 15:03 on 24 December (attempt 2 of 3)."
        );
        assert_eq!(stop_explained_by(&asked), Some(CUT_OFF_NOTICE));
    }
}

/// The reader sees what they asked, as they asked it, and not what cagents
/// told the agent about it.
#[test]
#[cfg(feature = "host")]
fn a_prompt_given_again_reads_as_it_was_asked() {
    use super::{
        CONTINUE_AFTER_CUT, CONTINUE_ON_ACCOUNT, Item, ItemContent, Phase, Role, ask_again,
        continue_after_cut, continue_on_account, internal_prompt, recognize_internal_prompt,
    };
    let item = |text: String| Item {
        id: "prompt".into(),
        role: Role::User,
        content: ItemContent::Text {
            text,
            thinking: false,
            phase: Phase::default(),
        },
        started_at: None,
        at: None,
    };
    let cut = |went_down| {
        let cut = crate::agent_execution::CutOff {
            times: 1,
            went_on_ms: None,
            went_down,
        };
        continue_after_cut("15:03 on 24 December", &cut)
    };
    let moved = continue_on_account("Continued on Work", CONTINUE_ON_ACCOUNT, 2);
    for notice in [cut(true), cut(false), moved, CONTINUE_AFTER_CUT.to_owned()] {
        for prompt in ["Fix [Image 1].\n\nThen push.", "/review the branch"] {
            let text = ask_again(prompt, &notice);
            assert!(text.starts_with(prompt) && text.contains(&notice), "{text}");
            assert_eq!(
                super::OpeningTitle::from_text(&text),
                super::OpeningTitle::from_text(prompt)
            );
            let mut asked = item(text);
            assert!(recognize_internal_prompt(&mut asked));
            assert_eq!(asked, item(prompt.into()));
            assert!(!recognize_internal_prompt(&mut asked));
        }
        // Only files were sent.
        let alone = ask_again("", &notice);
        assert_eq!(super::prompt_end(&alone), Some(alone.len()));
        assert!(matches!(
            internal_prompt(&item(alone)),
            Some(ItemContent::Delivery { .. })
        ));
    }
    let quoted = format!("Why did it say {:?}?", ask_again("Go", &cut(true)));
    assert_eq!(internal_prompt(&item(quoted)), None);
}

/// The prompt the daemon sends to carry on a turn an update stopped
/// reads as cagents' note, its words on demand, and nothing else does.
#[test]
fn only_the_prompt_cagents_sent_reads_as_its_note() {
    use super::{
        CONTINUE_AFTER_UPDATE, CONTINUED_AFTER_UPDATE_NOTICE, DeliveryKind, Item, ItemContent,
        Phase, Role, internal_prompt, recognize_internal_prompt,
    };
    let item = |role, text: &str, thinking| Item {
        id: "prompt".into(),
        role,
        content: ItemContent::Text {
            text: text.into(),
            thinking,
            phase: Phase::default(),
        },
        started_at: None,
        at: Some(7),
    };
    let mut sent = item(Role::User, &format!("{CONTINUE_AFTER_UPDATE}\n"), false);
    assert!(recognize_internal_prompt(&mut sent));
    assert_eq!(
        sent.content,
        ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: CONTINUED_AFTER_UPDATE_NOTICE.into(),
            body: CONTINUE_AFTER_UPDATE.into(),
        }
    );
    assert_eq!(
        (sent.id.as_str(), sent.role, sent.at),
        ("prompt", Role::User, Some(7))
    );
    // Recognizing it again changes nothing.
    assert!(!recognize_internal_prompt(&mut sent));
    for other in [
        item(Role::Assistant, CONTINUE_AFTER_UPDATE, false),
        item(Role::User, CONTINUE_AFTER_UPDATE, true),
        item(
            Role::User,
            &format!("Quote: {CONTINUE_AFTER_UPDATE}"),
            false,
        ),
        item(Role::User, "Carry on", false),
    ] {
        assert_eq!(internal_prompt(&other), None, "{other:?}");
    }
}

/// A provider records only that a turn was interrupted. What cagents asked
/// next tells its own stops from the person's.
#[test]
fn a_stop_is_explained_by_what_cagents_asked_next() {
    use super::{
        CONTINUE_AFTER_CUT, CONTINUE_AFTER_UPDATE, CONTINUE_PAST_LIMIT, CUT_OFF_NOTICE,
        CUT_SHORT_NOTICE, Item, ItemContent, Phase, Role, STOPPED_BY_UPDATE_NOTICE, ends_turn,
        explain_stop, is_stopped_notice, recognize_internal_prompt, stop_explained_by,
        stopped_notice,
    };
    let asked = |role, text: &str| Item {
        id: "next".into(),
        role,
        content: ItemContent::Text {
            text: text.into(),
            thinking: false,
            phase: Phase::default(),
        },
        started_at: None,
        at: None,
    };
    for (text, notice) in [
        (CONTINUE_AFTER_UPDATE, Some(STOPPED_BY_UPDATE_NOTICE)),
        (CONTINUE_AFTER_CUT, Some(CUT_OFF_NOTICE)),
        (CONTINUE_PAST_LIMIT, None),
        ("Carry on", None),
    ] {
        let mut next = asked(Role::User, text);
        assert_eq!(stop_explained_by(&next), notice, "{text}");
        // The note it is shown as explains the stop as well.
        recognize_internal_prompt(&mut next);
        assert_eq!(stop_explained_by(&next), notice, "{text}");
    }
    assert_eq!(
        stop_explained_by(&asked(Role::Assistant, CONTINUE_AFTER_UPDATE)),
        None
    );

    let mut marker = stopped_notice("stop".into());
    assert!(explain_stop(&mut marker, STOPPED_BY_UPDATE_NOTICE));
    assert!(is_stopped_notice(&marker.content));
    assert!(!explain_stop(&mut marker, STOPPED_BY_UPDATE_NOTICE));
    assert!(ends_turn(&marker.content));
    assert!(explain_stop(&mut marker, CUT_SHORT_NOTICE));
    assert!(!ends_turn(&marker.content));
    assert!(is_stopped_notice(&marker.content));
    let mut other = asked(Role::User, "Carry on");
    assert!(!explain_stop(&mut other, STOPPED_BY_UPDATE_NOTICE));
}

#[test]
fn a_side_answer_is_bounded_before_publication() {
    use super::{SideAnswer, SideOutcome};
    let text = "é".repeat(SideAnswer::MAX_TEXT_BYTES / 2);
    assert_eq!(
        SideAnswer::answered("at-limit", &text).outcome,
        SideOutcome::Answered(text.clone())
    );
    let oversized = format!("{text}a");
    for reply in [
        SideAnswer::answered("oversized", &oversized),
        SideAnswer::failed("oversized", &oversized),
        SideAnswer {
            id: "oversized".into(),
            outcome: SideOutcome::Answered(oversized.clone()),
        }
        .bounded(),
    ] {
        assert_eq!(reply.id, "oversized");
        assert!(matches!(reply.outcome, SideOutcome::Failed(reason) if reason.len() < 100));
    }
}

/// A refusal is one sentence in the provider's words: names keep their
/// capitals, and a long reason is cut at its first sentence.
#[test]
fn a_refused_side_question_says_why_in_one_sentence() {
    use super::SideQuestion;
    use crate::agent::Provider;
    assert_eq!(
        SideQuestion::refused(
            Provider::Codex,
            "OpenAI rejected the request. See https://status.example.com for details."
        ),
        "Codex couldn't answer (OpenAI rejected the request)."
    );
    assert_eq!(
        SideQuestion::refused(Provider::Claude, "  "),
        "Claude Code couldn't answer this side question."
    );
    // A failure the transcript recognises is said as it says it.
    assert_eq!(
        SideQuestion::refused(Provider::Claude, "The server is overloaded"),
        "Claude is temporarily at capacity."
    );
}

#[test]
fn a_side_question_is_refused_before_it_reaches_a_provider() {
    use super::{Command, SideExchange, SideQuestion};
    let question = |id: &str, text: &str, history: usize, answer: usize| SideQuestion {
        id: id.into(),
        question: text.into(),
        history: (0..history)
            .map(|_| SideExchange {
                question: "q".into(),
                answer: "a".repeat(answer),
            })
            .collect(),
    };
    assert!(
        question("id", "why?", SideQuestion::MAX_HISTORY, 1)
            .validate()
            .is_ok()
    );
    assert!(question("", "why?", 0, 0).validate().is_err());
    assert!(question(&"x".repeat(129), "why?", 0, 0).validate().is_err());
    assert!(question("id", "   ", 0, 0).validate().is_err());
    assert!(
        question("id", &"x".repeat(SideQuestion::MAX_QUESTION + 1), 0, 0)
            .validate()
            .is_err()
    );
    assert!(
        question("id", "why?", SideQuestion::MAX_HISTORY + 1, 1)
            .validate()
            .is_err()
    );
    assert!(
        question("id", "why?", 2, SideQuestion::MAX_HISTORY_BYTES / 2)
            .validate()
            .is_err()
    );
    // Neither asking nor answering is work or a file query.
    let command = Command::SideQuestion(question("id", "why?", 0, 0));
    assert!(!command.gives_work());
    assert!(!command.queries_file_changes());
}

/// Only a command that starts nothing and changes nothing is a question to
/// the provider, however it is typed or sent.
#[test]
fn a_command_only_asks_where_nothing_comes_of_it() {
    use super::PromptMode;
    use crate::agent::Provider;
    let slash = |text: &str| Command::Slash {
        command: text.into(),
    };
    let steer = |text: &str| Command::Prompt {
        text: text.into(),
        attachments: Vec::new(),
        mode: PromptMode::Steer,
    };
    for text in ["/goal", " /GOAL\n", "/goal edit"] {
        assert!(slash(text).only_asks(Provider::Codex), "{text:?}");
        assert!(steer(text).only_asks(Provider::Codex), "{text:?}");
        for other in [Provider::Claude, Provider::Omp] {
            assert!(!slash(text).only_asks(other), "{text:?} to {other:?}");
        }
    }
    for text in [
        "/goal Fix the build",
        "/goal edit the readme",
        "/goal clear",
        "/goal pause",
        "/goal resume",
        "/goals",
        "/clear",
        "goal",
        "What is the goal?",
    ] {
        assert!(!slash(text).only_asks(Provider::Codex), "{text:?}");
        assert!(!steer(text).only_asks(Provider::Codex), "{text:?}");
    }
    assert!(!Command::Compact.only_asks(Provider::Codex));
}

/// A message whose outcome only the provider's reply tells is not taken for
/// refused where that reply never comes.
#[test]
fn a_message_answered_by_its_own_reply_is_unknown_without_one() {
    use super::PromptMode;
    use crate::agent::Provider;
    let awaits = |provider, mode| {
        Command::Prompt {
            text: "And the docs".into(),
            attachments: Vec::new(),
            mode,
        }
        .awaits_prompt_receipt(provider)
    };
    for mode in [PromptMode::Send, PromptMode::Steer, PromptMode::Queue] {
        let send = mode == PromptMode::Send;
        assert_eq!(awaits(Provider::Omp, mode), send, "{mode:?}");
        assert_eq!(awaits(Provider::Codex, mode), !send, "{mode:?}");
        assert!(!awaits(Provider::Claude, mode), "{mode:?}");
    }
    assert!(!Command::Interrupt.awaits_prompt_receipt(Provider::Codex));
    // Codex answers a `/goal`; Claude has a command once it is written.
    let goal = Command::Slash {
        command: "/goal Fix the build".into(),
    };
    assert!(goal.awaits_prompt_receipt(Provider::Codex));
    assert!(!goal.awaits_prompt_receipt(Provider::Claude));
}

#[test]
fn transcript_part_ids_round_trip_and_reject_partial_claims() {
    let part = super::TranscriptPart {
        item: "msg:native-part:opaque",
        index: 3,
        layout: "text",
        fields: [(262_144, 393_216), (0, 0)],
    };
    let id = part.id();
    assert_eq!(
        id,
        "msg:native-part:opaque:native-part:3:text:262144-393216:0-0"
    );
    assert_eq!(super::TranscriptPart::parse(&id), Some(part));
    for claim in [
        "opaque:native-part:1",
        "msg:native-part:0:text:0-1:0-0",
        "msg:native-part:1:text:9-1:0-0",
        "msg:native-part:1:text:0-1:0-0:extra",
        "msg:native-part:x:text:0-1:0-0",
    ] {
        assert_eq!(super::TranscriptPart::parse(claim), None, "{claim}");
    }
}

/// A chat's helper or daemon may still be of the version that gave an
/// Antigravity thought as what the agent said between its steps.
#[test]
fn a_thought_an_older_version_narrated_reads_as_a_thought() {
    use super::{Item, ItemContent, Phase, Role, TranscriptPart};
    let item = |id: &str, thinking, phase| Item {
        started_at: Some(1),
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: "Discovered a build.".into(),
            thinking,
            phase,
        },
        at: Some(2),
    };
    let long = TranscriptPart {
        item: "acp-thought:step-3",
        index: 1,
        layout: "text",
        fields: [(8, 16), (0, 0)],
    }
    .id();
    for id in ["acp-thought:step-3", long.as_str(), "acp:12"] {
        let narrated = item(id, false, Phase::Commentary);
        let thought = item(id, true, Phase::Final);
        let wire = postcard::to_stdvec(&narrated).unwrap();
        assert_eq!(postcard::from_bytes::<Item>(&wire).unwrap(), thought);
        let record = serde_json::to_string(&narrated).unwrap();
        assert_eq!(serde_json::from_str::<Item>(&record).unwrap(), thought);
    }
    for said in [
        item("acp-message:step-3", false, Phase::Final),
        item("acp:12", false, Phase::Final),
        item("msg-1:0", false, Phase::Commentary),
        Item {
            role: Role::System,
            ..item("acp:12", false, Phase::Commentary)
        },
    ] {
        let wire = postcard::to_stdvec(&said).unwrap();
        assert_eq!(postcard::from_bytes::<Item>(&wire).unwrap(), said);
    }
}

#[test]
fn request_kind_roundtrips_and_legacy_json_requires_explicit_approval() {
    let legacy = serde_json::json!({"id":"request","title":"Prompt","description":"","fields":[],"actions":[]});
    let mut request: super::Request = serde_json::from_value(legacy).unwrap();
    assert_eq!(request.kind, super::RequestKind::Approval);
    for kind in [
        super::RequestKind::Approval,
        super::RequestKind::Question,
        super::RequestKind::Consent,
        super::RequestKind::Plan,
    ] {
        request.kind = kind;
        let bytes = postcard::to_stdvec(&request).unwrap();
        assert_eq!(
            postcard::from_bytes::<super::Request>(&bytes).unwrap(),
            request
        );
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(
            serde_json::from_value::<super::Request>(json).unwrap(),
            request
        );
    }
    // A client from before plan requests is sent a plan as an approval,
    // with the same actions, which it answers the same way.
    let older = crate::terminal_ipc::PLAN_REQUESTS - 1;
    request.kind = super::RequestKind::Plan;
    let sent = |request: &super::Request| {
        crate::terminal_ipc::encoding_for(older, || postcard::to_stdvec(request)).unwrap()
    };
    let plan = sent(&request);
    request.kind = super::RequestKind::Approval;
    assert_eq!(plan, sent(&request));
}

/// Many subagents launched, most finished, a few at work, one asking, one
/// on its own background work, one failed, and rows known only from a
/// listing: the status line's counts are the live phases of exactly the rows
/// the Agents list shows as live.
#[test]
fn a_subagent_fleet_is_counted_by_the_phase_each_row_shows() {
    let row = |status, waiting, detail: &str| Subagent {
        id: String::new(),
        kind: String::new(),
        description: String::new(),
        status,
        model: None,
        waiting,
        detail: detail.into(),
        background: false,
        items: Vec::new(),
    };
    let mut snapshot = Snapshot::default();
    snapshot
        .subagents
        .extend((0..20).map(|_| row(ToolStatus::Succeeded, false, "")));
    snapshot.subagents.extend([
        row(ToolStatus::Running, false, ""),
        row(ToolStatus::Running, false, ""),
        row(ToolStatus::Running, false, ""),
        row(ToolStatus::Running, true, ""),
        row(ToolStatus::Waiting, false, ""),
        row(ToolStatus::Failed, false, ""),
        row(ToolStatus::Stopped, false, ""),
        row(ToolStatus::Ended, false, ""),
        row(ToolStatus::Denied, false, ""),
        row(ToolStatus::Running, false, UNLOADED_CHILD_RUNNING),
        row(ToolStatus::Succeeded, false, UNLOADED_CHILD),
        row(ToolStatus::Waiting, false, UNLOADED_CHILD),
    ]);
    let activity = snapshot.subagent_activity();
    assert_eq!(
        (
            activity.working,
            activity.waiting,
            activity.on_background_work,
            activity.failed.len(),
        ),
        (3, 1, 1, 1)
    );
    let live = snapshot
        .subagents
        .iter()
        .filter(|agent| agent.is_live())
        .count();
    assert_eq!(
        live,
        activity.working + activity.waiting + activity.on_background_work
    );
    let earlier = snapshot
        .subagents
        .iter()
        .filter(|agent| agent.phase() == SubagentPhase::Earlier)
        .count();
    assert_eq!(earlier, 3);
}

#[test]
fn an_agent_waiting_on_its_background_work_keeps_its_conversation_working_without_asking_for_the_user()
 {
    let mut snapshot = Snapshot::default();
    snapshot.subagents.push(Subagent {
        id: "tool".into(),
        kind: String::new(),
        description: String::new(),
        status: ToolStatus::Waiting,
        model: None,
        waiting: false,
        detail: String::new(),
        background: true,
        items: Vec::new(),
    });
    // Closing the conversation would end it, so an update or a cleanup
    // that waits for idle waits for it too.
    assert!(snapshot.holds_work());
    // `Waiting` means the person is needed, and nothing here needs them.
    // Nor has the conversation finished: the agent reports back when its
    // work ends, so its row, tab and card say what it waits for.
    assert!(snapshot.is_working() && !snapshot.has_finished());
    assert_eq!(snapshot.activity(), crate::agent::ActivityState::Background);
    // An interrupt kills it, as recorded from Claude Code, so a person is
    // warned as for running work.
    let capabilities = Capabilities {
        interrupt_stops_background: true,
        ..Capabilities::default()
    };
    assert!(snapshot.subagents[0].stopped_by_interrupt(&capabilities));
    // Its work ended and it reported back: the conversation has finished.
    snapshot.subagents[0].status = ToolStatus::Succeeded;
    assert_eq!(snapshot.activity(), crate::agent::ActivityState::Idle);
    snapshot.exited = true;
    assert_eq!(snapshot.activity(), crate::agent::ActivityState::Unknown);
}

/// A waiting conversation says what it waits for, from the kind of the
/// request its provider raised; a permission outranks a question, and a
/// wait no request explains stays plain waiting.
#[test]
fn a_waiting_conversation_is_classified_by_its_requests() {
    use crate::agent::ActivityState;
    let request = |kind| super::Request {
        kind,
        id: format!("{kind:?}"),
        title: String::new(),
        description: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
        subject: None,
    };
    let mut snapshot = super::Snapshot::default();
    for (kinds, expected) in [
        (vec![RequestKind::Question], ActivityState::Question),
        (vec![RequestKind::Approval], ActivityState::Approval),
        (vec![RequestKind::Consent], ActivityState::Waiting),
        (
            vec![RequestKind::Question, RequestKind::Consent],
            ActivityState::Question,
        ),
        (
            vec![RequestKind::Consent, RequestKind::Question],
            ActivityState::Question,
        ),
        (
            vec![RequestKind::Question, RequestKind::Approval],
            ActivityState::Approval,
        ),
        (
            vec![RequestKind::Approval, RequestKind::Question],
            ActivityState::Approval,
        ),
        (vec![RequestKind::Plan], ActivityState::Plan),
        (
            vec![RequestKind::Question, RequestKind::Plan],
            ActivityState::Plan,
        ),
        (
            vec![RequestKind::Plan, RequestKind::Approval],
            ActivityState::Approval,
        ),
    ] {
        snapshot.requests = kinds.into_iter().map(request).collect();
        assert_eq!(snapshot.activity(), expected);
    }
    snapshot.requests.clear();
    snapshot.waiting = true;
    assert_eq!(snapshot.activity(), ActivityState::Waiting);
}

/// Nothing waits on a question whose provider exited: it neither holds the
/// conversation nor hides the usage limit that stopped it. It stays for its
/// reader, who may have typed an answer.
#[test]
fn a_question_whose_provider_exited_holds_nothing() {
    let mut snapshot = super::Snapshot {
        requests: vec![super::Request {
            kind: RequestKind::Question,
            id: "question".into(),
            title: String::new(),
            description: String::new(),
            fields: Vec::new(),
            actions: Vec::new(),
            subject: None,
        }],
        ..Default::default()
    };
    assert_eq!(snapshot.open_requests().len(), 1);
    assert!(snapshot.turn_accepted());
    assert!(snapshot.holds_work());
    assert!(snapshot.work_hold().turn);

    snapshot.exited = true;
    assert!(snapshot.open_requests().is_empty());
    assert!(!snapshot.turn_accepted());
    assert!(!snapshot.holds_work());
    assert!(!snapshot.work_hold().turn);
    assert_eq!(snapshot.requests.len(), 1);
}

/// The request a session's line and notification describe is the one
/// its activity names: the first of the highest rank, not merely the
/// first, so a question asked before an approval doesn't read as one.
#[test]
fn the_leading_request_is_the_first_that_holds_the_agent_up_most() {
    let request = |kind, id: &str| super::Request {
        kind,
        id: id.into(),
        title: String::new(),
        description: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
        subject: None,
    };
    let leading = |requests: &[super::Request]| {
        super::leading_request(requests).map(|request| request.id.clone())
    };
    assert_eq!(leading(&[]), None);
    assert_eq!(
        leading(&[
            request(RequestKind::Question, "question"),
            request(RequestKind::Approval, "first approval"),
            request(RequestKind::Approval, "second approval"),
        ]),
        Some("first approval".into())
    );
    assert_eq!(
        leading(&[
            request(RequestKind::Consent, "form"),
            request(RequestKind::Question, "question"),
            request(RequestKind::Plan, "plan"),
        ]),
        Some("plan".into())
    );
    assert_eq!(
        leading(&[
            request(RequestKind::Consent, "form"),
            request(RequestKind::Consent, "other form"),
        ]),
        Some("form".into())
    );
}

#[test]
fn older_subagent_snapshots_default_to_unknown_model_and_child_waiting_is_visible() {
    let mut agent: super::Subagent = serde_json::from_value(serde_json::json!({
        "id":"child", "kind":"Codex agent", "description":"", "status":"Running", "items":[]
    }))
    .unwrap();
    assert_eq!(agent.model, None);
    assert!(!agent.waiting);
    assert!(agent.detail.is_empty());
    agent.waiting = true;
    let mut snapshot = super::Snapshot::default();
    snapshot.subagents.push(agent);
    assert_eq!(snapshot.activity(), crate::agent::ActivityState::Waiting);
    snapshot.subagents[0].waiting = false;
    assert_eq!(snapshot.activity(), crate::agent::ActivityState::Working);
    snapshot.subagents[0].status = super::ToolStatus::Succeeded;
    assert_eq!(snapshot.activity(), crate::agent::ActivityState::Idle);
}

#[test]
fn delegated_work_keeps_card_active_without_blocking_parent_prompts() {
    let mut snapshot = super::Snapshot::default();
    snapshot.subagents.push(super::Subagent {
        model: None,
        waiting: false,
        detail: String::new(),
        id: "child".into(),
        kind: String::new(),
        description: String::new(),
        status: super::ToolStatus::Running,
        background: false,
        items: Vec::new(),
    });
    assert!(!snapshot.busy);
    assert!(snapshot.is_working());
    assert_eq!(snapshot.activity(), super::ActivityState::Working);
    assert!(snapshot.holds_work());
    snapshot.subagents[0].status = super::ToolStatus::Succeeded;
    assert_eq!(snapshot.activity(), super::ActivityState::Idle);
    assert!(!snapshot.holds_work());
}

use super::*;

#[test]
fn delivery_headings_name_the_sender_before_any_summary() {
    use DeliveryKind::*;
    assert_eq!(
        delivery_heading(Message, "tester", "", "CI is down"),
        "Message from tester: CI is down"
    );
    // A permission request is what is asked, by the chat that asks it.
    assert_eq!(
        delivery_heading(
            Message,
            "Fix the tests",
            "5f0c1a52",
            "Asks permission for: cargo test"
        ),
        "Fix the tests: cargo test"
    );
    assert_eq!(
        delivery_heading(Report, "", "a17925ac2cee519e2", ""),
        "Report from agent a17925ac"
    );
    assert_eq!(
        delivery_heading(Report, "", "a1", "Agent \"Review\" finished"),
        "Agent \"Review\" finished"
    );
    assert_eq!(
        delivery_heading(Notice, "", "", ""),
        "Background work changed state"
    );
}

#[test]
fn terminal_handoff_uses_confirmed_claude_permissions_without_changing_identity() {
    let launch = Launch {
        provider: Provider::Claude,
        recipe: LaunchRecipe {
            program: "claude".into(),
            arguments: vec![
                "--permission-mode=manual".into(),
                "--dangerously-skip-permissions".into(),
                "--model".into(),
                "opus".into(),
            ],
            working_directory: "/project".into(),
            environment: [("CLAUDE_CONFIG_DIR".into(), "/selected-account".into())].into(),
            unset_environment: ["ANTHROPIC_API_KEY".into()].into(),
        },
        session_id: Some("d1714898-6c54-4727-8113-0d5b9db7aeb9".into()),
        draft_model: None,
    };
    let recipe = launch
        .terminal_recipe_with_permission_mode(Some("acceptEdits"))
        .unwrap();
    assert_eq!(
        recipe.arguments,
        [
            "--model",
            "opus",
            "--resume",
            "d1714898-6c54-4727-8113-0d5b9db7aeb9",
            "--permission-mode",
            "acceptEdits"
        ]
    );
    assert_eq!(recipe.environment, launch.recipe.environment);
    assert_eq!(recipe.unset_environment, launch.recipe.unset_environment);
    assert_eq!(recipe.working_directory, launch.recipe.working_directory);
    assert!(
        launch
            .recipe
            .arguments
            .iter()
            .any(|argument| argument == "--dangerously-skip-permissions")
    );
    assert_eq!(
        launch.terminal_recipe_with_permission_mode(None).ok(),
        launch.terminal_recipe()
    );
}

const CODEX_THREAD: &str = "d1714898-6c54-4727-8113-0d5b9db7aeb9";

fn codex_launch(session_id: Option<&str>, arguments: &[&str]) -> Launch {
    Launch {
        provider: Provider::Codex,
        recipe: LaunchRecipe {
            program: "codex".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/project".into(),
            environment: [("CODEX_HOME".into(), "/account".into())].into(),
            unset_environment: Default::default(),
        },
        session_id: session_id.map(Into::into),
        draft_model: None,
    }
}

/// Codex sets a resumed thread to the permission options it is given, and
/// won't resume one on another server with any. With none it keeps the
/// thread's own, which a chat changes as it changes its mode.
#[test]
fn a_codex_terminal_resumes_with_its_threads_own_permissions() {
    const BYPASS: &str = "--dangerously-bypass-approvals-and-sandbox";
    let recorded: &[&[&str]] = &[
        &[],
        &[BYPASS],
        &["-a", "never", "-s", "danger-full-access"],
        &["--ask-for-approval=on-request", "--sandbox=read-only"],
        &["--add-dir", "../lib"],
        &["--add-dir=../lib", "-s", "workspace-write"],
        &["-c", "approval_policy=never"],
        &["--config=sandbox_mode=\"danger-full-access\""],
        &["-c", "sandbox_workspace_write.network_access=true"],
        &["-c", "default_permissions=full"],
        &["-c", "permissions.full.network.enabled=true"],
        &["-c", "network.enabled=true"],
        &["-c", "approvals_reviewer=user"],
    ];
    for remote in ["unix://", "unix:///run/cagents-codex-1/control.sock"] {
        for options in recorded {
            let launch = codex_launch(
                Some(CODEX_THREAD),
                &[
                    &["--remote", remote, "-c", "model_verbosity=low"],
                    *options,
                    &["--model", "gpt-5"],
                ]
                .concat(),
            );
            // Unchanged, tightened, loosened, a pair, and not reported yet.
            for mode in [
                Some("yolo"),
                Some("readOnly"),
                Some("workspaceWrite"),
                Some("never/workspace-write"),
                None,
            ] {
                let recipe = launch.terminal_recipe_with_permission_mode(mode).unwrap();
                assert_eq!(
                    recipe.arguments,
                    [
                        "resume",
                        CODEX_THREAD,
                        "--remote",
                        remote,
                        "-c",
                        "model_verbosity=low",
                        "--model",
                        "gpt-5"
                    ],
                    "{options:?} {mode:?}"
                );
                assert_eq!(recipe.environment, launch.recipe.environment);
                assert_eq!(recipe.working_directory, launch.recipe.working_directory);
                assert!(launch.resumes_in_terminal(&recipe), "{options:?}");
            }
            // An older daemon returned the chat with the options it recorded.
            assert!(launch.resumes_in_terminal(&launch.terminal_recipe().unwrap()));
        }
    }
}

/// Only the options it was launched with may tell a Codex terminal from the
/// chat's resume.
#[test]
fn a_codex_chat_refuses_a_terminal_that_differs_in_more_than_permissions() {
    let launch = codex_launch(
        Some(CODEX_THREAD),
        &[
            "--dangerously-bypass-approvals-and-sandbox",
            "--model",
            "gpt-5",
        ],
    );
    let returned = launch
        .terminal_recipe_with_permission_mode(Some("readOnly"))
        .unwrap();
    assert!(launch.resumes_in_terminal(&returned));
    let changed = |change: &dyn Fn(&mut LaunchRecipe)| {
        let mut recipe = returned.clone();
        change(&mut recipe);
        recipe
    };
    for wrong in [
        changed(&|recipe| recipe.arguments.push("--search".into())),
        changed(&|recipe| recipe.arguments.insert(0, "--search".into())),
        changed(&|recipe| {
            recipe
                .arguments
                .extend(["--sandbox".into(), "danger-full-access".into()]);
        }),
        changed(&|recipe| *recipe.arguments.last_mut().unwrap() = "anything".into()),
        changed(&|recipe| recipe.arguments[1] = "88888888-1111-4111-8111-111111111111".into()),
        changed(&|recipe| recipe.arguments[3] = "another".into()),
        changed(&|recipe| recipe.working_directory = "/elsewhere".into()),
        changed(&|recipe| recipe.program = "claude".into()),
        changed(&|recipe| {
            recipe
                .environment
                .insert("CODEX_HOME".into(), "/another".into());
        }),
    ] {
        assert!(!launch.resumes_in_terminal(&wrong), "{wrong:?}");
    }
}

/// Released versions refuse a whole update checkpoint holding a launch they
/// have no resume for, so this one offers none for Codex's other name for the
/// switch either.
#[test]
fn a_codex_launch_by_the_switchs_other_name_has_no_resume() {
    let launch = codex_launch(Some(CODEX_THREAD), &["--yolo"]);
    assert_eq!(launch.terminal_recipe(), None);
    assert!(launch.terminal_recipe_with_permission_mode(None).is_err());
}

/// A new thread has no permissions of its own for Codex to restore.
#[test]
fn a_new_codex_terminal_starts_in_the_mode_the_chat_showed() {
    let terminal = |recorded: &[&str], mode| {
        let mut recipe = codex_launch(None, recorded).recipe;
        apply_terminal_permission_mode(&mut recipe, Provider::Codex, mode).unwrap();
        recipe.arguments
    };
    let edits = [
        "--ask-for-approval",
        "on-request",
        "--sandbox",
        "workspace-write",
    ];
    assert_eq!(terminal(&[], Some("workspaceWrite")), edits);
    assert_eq!(terminal(&["--yolo"], Some("workspaceWrite")), edits);
    assert_eq!(terminal(&edits, Some("workspaceWrite")), edits);
    assert_eq!(terminal(&edits, None), edits);
    assert_eq!(terminal(&["--yolo"], None), ["--yolo"]);
    assert_eq!(terminal(&["--yolo"], Some("yolo")), ["--yolo"]);
    let elsewhere = ["--add-dir", "../lib", "--sandbox", "read-only"];
    assert_eq!(
        terminal(&elsewhere, Some("yolo")),
        [
            "--add-dir",
            "../lib",
            "--dangerously-bypass-approvals-and-sandbox"
        ]
    );
    // A policy Codex's own option no longer takes.
    assert_eq!(
        terminal(&["--yolo"], Some("on-failure/workspace-write")),
        [
            "--config",
            "approval_policy=on-failure",
            "--sandbox",
            "workspace-write"
        ]
    );

    let mut recipe = codex_launch(None, &["--yolo"]).recipe;
    let refusal = apply_terminal_permission_mode(&mut recipe, Provider::Codex, Some("sometimes"))
        .unwrap_err();
    assert!(refusal.contains("Choose a supported mode in chat"));
    assert_eq!(recipe.arguments, ["--yolo"]);
}

#[cfg(any(feature = "host", feature = "ui"))]
#[test]
fn a_fresh_claude_chat_uses_its_accounts_configured_default_mode() {
    let config = tempfile::tempdir().unwrap();
    std::fs::write(
        config.path().join("settings.json"),
        r#"{"permissions":{"defaultMode":"auto"}}"#,
    )
    .unwrap();
    let account = crate::account::Account::managed(
        Provider::Claude,
        uuid::Uuid::new_v4(),
        config.path().into(),
    );
    let session = fresh_session(
        Provider::Claude,
        crate::model::TerminalId::new(),
        config.path().into(),
        &account,
    )
    .unwrap();
    assert_eq!(
        session.launch.recipe.arguments,
        ["--permission-mode", "auto"]
    );

    std::fs::create_dir(config.path().join("project")).unwrap();
    std::fs::create_dir(config.path().join("project/.claude")).unwrap();
    std::fs::write(
        config.path().join("project/.claude/settings.json"),
        r#"{"permissions":{"defaultMode":"plan"}}"#,
    )
    .unwrap();
    let project_session = fresh_session(
        Provider::Claude,
        crate::model::TerminalId::new(),
        config.path().join("project"),
        &account,
    )
    .unwrap();
    assert!(project_session.launch.recipe.arguments.is_empty());
}

/// Moving a conversation between the system Claude login, whose home
/// is left unset, and a linked one is an account recovery both ways.
#[test]
#[cfg(any(feature = "host", feature = "ui"))]
fn moving_between_an_unset_and_a_linked_home_is_an_account_recovery() {
    let user = |name: &str| (name == "HOME").then(|| "/home/a".to_owned());
    let system = crate::account::Account::system(Provider::Claude);
    let linked = crate::account::Account::linked(
        Provider::Claude,
        uuid::Uuid::from_u128(7),
        "/home/a/.claude-work".into(),
    );
    let mut source = fresh_session(
        Provider::Claude,
        crate::model::TerminalId::new(),
        "/".into(),
        &system,
    )
    .unwrap();
    source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    system
        .bind_home_in(&mut source.launch.recipe, &user)
        .unwrap();
    assert!(
        source
            .launch
            .recipe
            .unset_environment
            .contains("CLAUDE_CONFIG_DIR")
    );
    let moved = |from: &Session, to: &crate::account::Account| {
        let mut replacement = from.clone();
        replacement.id = crate::model::TerminalId::new();
        replacement.proof = None;
        replacement.terminal = None;
        to.bind_home_in(&mut replacement.launch.recipe, &user)
            .unwrap();
        replacement
    };
    let on_linked = moved(&source, &linked);
    assert!(is_account_recovery(&source, &on_linked));
    assert!(is_account_recovery(&on_linked, &moved(&on_linked, &system)));
    // A conversation from before cagents kept how firmly it holds to its
    // account may keep that from now on. One that was free to move may be
    // kept where someone moved it, and never the other way around.
    let mut kept = on_linked.clone();
    crate::account::routing::Hold::Preferred.record(&mut kept.launch.recipe);
    assert!(is_account_recovery(&source, &kept));
    let mut changed = moved(&kept, &system);
    assert!(is_account_recovery(&kept, &changed));
    crate::account::routing::Hold::Pinned.record(&mut changed.launch.recipe);
    assert!(is_account_recovery(&kept, &changed));
    assert!(!is_account_recovery(&changed, &kept));
    // Staying on the same home changes no account.
    assert!(!is_account_recovery(&source, &moved(&source, &system)));
}

#[test]
#[cfg(any(feature = "host", feature = "ui"))]
fn antigravity_recovery_changes_only_the_selected_home() {
    let provider = Provider::Antigravity;
    let account = crate::account::Account::system(provider);
    let mut source = fresh_session(
        provider,
        crate::model::TerminalId::new(),
        "/work".into(),
        &account,
    )
    .unwrap();
    source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    source.launch.recipe.arguments = vec!["--model".into(), "gemini".into()];
    let mut replacement = source.clone();
    replacement.id = crate::model::TerminalId::new();
    let account = crate::account::Account::linked(provider, uuid::Uuid::new_v4(), "/linked".into());
    account.bind_home(&mut replacement.launch.recipe).unwrap();
    assert!(is_account_recovery(&source, &replacement));
    assert!(is_account_recovery(&replacement, &source));
    replacement.launch.recipe.arguments.push("--sandbox".into());
    assert!(!is_account_recovery(&source, &replacement));
}

/// A Codex chat that a person began by hand names no server, and on another
/// account it can be given one of its own.
#[test]
#[cfg(any(feature = "host", feature = "ui"))]
fn a_codex_chat_begun_by_hand_is_recovered_on_another_account_with_its_own_server() {
    let provider = Provider::Codex;
    let account = crate::account::Account::system(provider);
    let mut source = fresh_session(
        provider,
        crate::model::TerminalId::new(),
        "/work".into(),
        &account,
    )
    .unwrap();
    let thread = uuid::Uuid::new_v4().to_string();
    source.launch.session_id = Some(thread.clone());
    source.launch.recipe.arguments = vec!["resume".into(), thread];
    let mut replacement = source.account_successor();
    let account = crate::account::Account::linked(provider, uuid::Uuid::new_v4(), "/linked".into());
    account.bind_home(&mut replacement.launch.recipe).unwrap();
    assert!(is_account_recovery(&source, &replacement));
    let allocator = crate::model::HostSessionProof {
        host_session_id: "session".into(),
        boot_id: "boot".into(),
        host_incarnation: "incarnation".into(),
    };
    assert!(replacement.claim_owned_codex_listener_for_unserved_thread(
        std::path::Path::new("/run/cagents"),
        &allocator
    ));
    assert!(is_account_recovery(&source, &replacement));
    replacement.launch.recipe.arguments.push("--search".into());
    assert!(!is_account_recovery(&source, &replacement));
}

/// A conversation on the system login exports the home its sign-in
/// does, and its probe reads: none unless cagents was started with one,
/// so the CLI keeps one record of who the login is, in `~/.claude.json`.
#[test]
#[cfg(any(feature = "host", feature = "ui"))]
fn a_system_conversation_exports_the_home_its_probe_reads() {
    let system = crate::account::Account::system(Provider::Claude);
    let session = fresh_session(
        Provider::Claude,
        crate::model::TerminalId::new(),
        "/".into(),
        &system,
    )
    .unwrap();
    assert_eq!(
        session
            .launch
            .recipe
            .environment
            .get("CLAUDE_CONFIG_DIR")
            .map(std::path::PathBuf::from),
        system.launch_home()
    );
    assert_eq!(system.probe_environment(), None);
    // Left unset rather than out, so a daemon started with its own
    // `CLAUDE_CONFIG_DIR` does not hand it on.
    assert_eq!(
        session
            .launch
            .recipe
            .unset_environment
            .contains("CLAUDE_CONFIG_DIR"),
        system.launch_home().is_none()
    );
    if std::env::var_os("CLAUDE_CONFIG_DIR").is_none() {
        assert_eq!(system.launch_home(), None);
    }
}

#[test]
#[cfg(any(feature = "host", feature = "ui"))]
fn claude_default_permissions_use_the_launch_home_and_account_settings_layer() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".claude");
    let cwd = home.path().join("project");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        config.join("settings.json"),
        r#"{"permissions":{"defaultMode":"auto"}}"#,
    )
    .unwrap();
    std::fs::write(
        config.join("settings.local.json"),
        r#"{"permissions":{"defaultMode":"plan"}}"#,
    )
    .unwrap();
    let mut recipe = LaunchRecipe {
        unset_environment: ["CLAUDE_CONFIG_DIR".into()].into(),
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: cwd,
        environment: [("HOME".into(), home.path().to_string_lossy().into_owned())].into(),
    };
    assert_eq!(
        claude_configured_default_mode(&recipe).as_deref(),
        Some("auto")
    );
    recipe.working_directory = home.path().into();
    assert_eq!(claude_configured_default_mode(&recipe), None);
    recipe.working_directory = home.path().join("project");
    recipe.unset_environment.clear();
    recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "../.claude".into());
    assert_eq!(
        claude_configured_default_mode(&recipe).as_deref(),
        Some("auto")
    );
    recipe.unset_environment = ["HOME".into(), "CLAUDE_CONFIG_DIR".into()].into();
    assert_eq!(claude_configured_default_mode(&recipe), None);
}

/// cagents pins the system choice only on a managed account's native
/// conversation; the account's terminal reads its own home's settings.
#[test]
#[cfg(feature = "host")]
fn a_managed_claude_terminal_reads_its_own_settings() {
    let directory = tempfile::tempdir().unwrap();
    let homes = crate::account::home::Homes::at(directory.path().join("accounts"));
    let account = homes.path(Provider::Claude, uuid::Uuid::new_v4());
    let system = directory.path().join("system");
    let project = directory.path().join("project");
    for path in [&account, &system, &project] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(
        system.join("settings.json"),
        r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
    )
    .unwrap();
    std::fs::write(
        account.join("settings.json"),
        r#"{"permissions":{"defaultMode":"plan"}}"#,
    )
    .unwrap();
    let recipe = LaunchRecipe {
        unset_environment: ["HOME".into(), "CLAUDE_CODE_PERMISSION_MODE".into()].into(),
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: project,
        environment: [("CLAUDE_CONFIG_DIR".into(), account.display().to_string())].into(),
    };
    assert_eq!(
        claude_configured_default_mode_in(&recipe, Some(&homes), Some(&system)).as_deref(),
        Some("bypassPermissions")
    );
    assert_eq!(
        claude_settings_default_mode(&recipe).as_deref(),
        Some("plan")
    );
}

#[test]
#[cfg(feature = "host")]
fn malformed_project_claude_settings_does_not_fall_through_to_user_bypass() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("claude-config");
    let project = directory.path().join("project");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(project.join(".claude")).unwrap();
    std::fs::write(
        config.join("settings.json"),
        r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
    )
    .unwrap();
    let recipe = LaunchRecipe {
        unset_environment: ["HOME".into(), "CLAUDE_CODE_PERMISSION_MODE".into()].into(),
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: project.clone(),
        environment: [("CLAUDE_CONFIG_DIR".into(), config.display().to_string())].into(),
    };
    assert_eq!(
        claude_settings_default_mode(&recipe).as_deref(),
        Some("bypassPermissions")
    );
    // A malformed project settings file fails closed for ceiling reads
    // instead of falling back to the user's bypassPermissions default, while
    // managed-account native launch pinning still keeps "manual" so a stale
    // managed-home bypassPermissions is never resurrected.
    let homes = crate::account::home::Homes::at(directory.path().join("accounts"));
    let managed = homes.path(Provider::Claude, uuid::Uuid::new_v4());
    let system = directory.path().join("system");
    std::fs::create_dir_all(&managed).unwrap();
    std::fs::create_dir_all(&system).unwrap();
    std::fs::write(
        managed.join("settings.json"),
        r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
    )
    .unwrap();
    std::fs::write(system.join("settings.json"), "{}").unwrap();
    let managed_recipe = LaunchRecipe {
        environment: [("CLAUDE_CONFIG_DIR".into(), managed.display().to_string())].into(),
        ..recipe.clone()
    };
    std::fs::write(project.join(".claude/settings.local.json"), "{not-json").unwrap();
    assert_eq!(claude_settings_default_mode(&recipe), None);
    assert_eq!(
        claude_configured_default_mode_in(&managed_recipe, Some(&homes), Some(&system)).as_deref(),
        Some("manual")
    );
    std::fs::remove_file(project.join(".claude/settings.local.json")).unwrap();
    // An explicit CLAUDE_CODE_PERMISSION_MODE env var outranks settings.
    let mut env_recipe = recipe.clone();
    env_recipe
        .unset_environment
        .remove("CLAUDE_CODE_PERMISSION_MODE");
    env_recipe
        .environment
        .insert("CLAUDE_CODE_PERMISSION_MODE".into(), "plan".into());
    assert_eq!(claude_settings_default_mode(&env_recipe), None);
    // An ancestor containing a regular file named `.claude` (ENOTDIR) is
    // treated as absent rather than breaking ceiling reads.
    let nested = directory.path().join("with-file/sub");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(directory.path().join("with-file/.claude"), "not a dir").unwrap();
    let nested_recipe = LaunchRecipe {
        working_directory: nested,
        ..recipe.clone()
    };
    assert_eq!(
        claude_settings_default_mode(&nested_recipe).as_deref(),
        Some("bypassPermissions")
    );
    // A project lock forbidding bypassPermissions downgrades user defaultMode
    // to manual instead of leaving bypassPermissions active.
    std::fs::write(
        project.join(".claude/settings.json"),
        r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
    )
    .unwrap();
    assert_eq!(
        claude_settings_default_mode(&recipe).as_deref(),
        Some("manual")
    );
}

#[test]
#[cfg(feature = "host")]
fn claude_settings_sandbox_reads_all_four_layers_and_fails_closed() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("home");
    let user_config = home.join(".claude");
    let parent = directory.path().join("workspace");
    let project = parent.join("project");
    let managed = directory.path().join("managed");
    for path in [&user_config, &project, &managed] {
        std::fs::create_dir_all(path).unwrap();
    }
    let recipe_at = |cwd: std::path::PathBuf| LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: cwd,
        environment: [("HOME".into(), home.display().to_string())].into(),
        unset_environment: ["CLAUDE_CONFIG_DIR".into()].into(),
    };
    let recipe = recipe_at(project.clone());
    let check = |recipe: &LaunchRecipe, args: &[&str]| {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        claude_settings_sandbox_in(recipe, &owned, &managed, false)
    };
    let check_observed = |recipe: &LaunchRecipe, args: &[&str]| {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        claude_settings_sandbox_in(recipe, &owned, &managed, true)
    };

    // Baseline: no settings files anywhere.
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Disabled);

    // 1. User layer (`~/.claude/settings.json`), including UTF-8 BOM.
    std::fs::write(
        user_config.join("settings.json"),
        "\u{feff}{\"sandbox\":{\"enabled\":true}}",
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Enabled);
    // `--setting-sources ""` skips the user/project/local layers, also beside
    // `--bare` or `--safe-mode`, which skip none themselves.
    assert_eq!(
        check(&recipe, &["--setting-sources", ""]),
        ClaudeSandbox::Disabled
    );
    for switch in ["--bare", "--safe-mode"] {
        assert_eq!(
            check(&recipe, &[switch]),
            ClaudeSandbox::Enabled,
            "{switch}"
        );
        assert_eq!(
            check(&recipe, &[switch, "--setting-sources", ""]),
            ClaudeSandbox::Disabled,
            "{switch}"
        );
    }

    // 2. Project layer (ancestor and cwd `.claude/settings.json`).
    std::fs::create_dir_all(parent.join(".claude")).unwrap();
    std::fs::write(
        parent.join(".claude/settings.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Disabled);
    // Beside `--bare`, the project layer counts unless the sources leave it out.
    assert_eq!(check(&recipe, &["--bare"]), ClaudeSandbox::Disabled);
    assert_eq!(
        check(&recipe, &["--bare", "--setting-sources", "user"]),
        ClaudeSandbox::Enabled
    );
    std::fs::create_dir_all(project.join(".claude")).unwrap();
    std::fs::write(
        project.join(".claude/settings.json"),
        r#"{"sandbox":{"enabled":true}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Enabled);
    // `--setting-sources user` ignores project layer, keeping user's `true`.
    assert_eq!(
        check(&recipe, &["--setting-sources", "user"]),
        ClaudeSandbox::Enabled
    );

    // 3. Local layer (`.claude/settings.local.json`), including HOME-only scope.
    std::fs::write(
        project.join(".claude/settings.local.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Disabled);
    assert_eq!(check(&recipe, &["--bare"]), ClaudeSandbox::Disabled);
    std::fs::write(
        user_config.join("settings.local.json"),
        r#"{"sandbox":{"enabled":true}}"#,
    )
    .unwrap();
    // Descendant under HOME does not inherit HOME's settings.local.json.
    let child_of_home = home.join("child");
    std::fs::create_dir_all(&child_of_home).unwrap();
    std::fs::write(
        user_config.join("settings.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    assert_eq!(
        check(&recipe_at(child_of_home.clone()), &[]),
        ClaudeSandbox::Disabled
    );
    // Running directly in HOME does read HOME/.claude/settings.local.json.
    assert_eq!(check(&recipe_at(home.clone()), &[]), ClaudeSandbox::Enabled);
    std::fs::remove_file(user_config.join("settings.local.json")).unwrap();
    // With a settings directory of its own, a session running directly in HOME
    // reads HOME/.claude/settings.json as its project's; a descendant doesn't.
    let with_own_settings = |cwd: std::path::PathBuf| {
        let mut recipe = recipe_at(cwd);
        recipe.unset_environment.remove("CLAUDE_CONFIG_DIR");
        recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            directory.path().join("account").display().to_string(),
        );
        recipe
    };
    std::fs::write(
        user_config.join("settings.json"),
        r#"{"sandbox":{"enabled":true}}"#,
    )
    .unwrap();
    assert_eq!(
        check(&with_own_settings(home.clone()), &[]),
        ClaudeSandbox::Enabled
    );
    assert_eq!(
        check(&with_own_settings(child_of_home), &[]),
        ClaudeSandbox::Disabled
    );
    std::fs::write(
        user_config.join("settings.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();

    // 4. CLI `--settings`: inline attribution JSON does not false-positive,
    // inline sandbox JSON enables, file path works, missing file fails closed.
    assert_eq!(
        check(&recipe, &["--settings", r#"{"attribution":false}"#]),
        ClaudeSandbox::Disabled
    );
    assert_eq!(
        check(
            &recipe,
            &["--bare", "--settings", r#"{"sandbox":{"enabled":true}}"#]
        ),
        ClaudeSandbox::Enabled
    );
    let cli_file = directory.path().join("extra-settings.json");
    std::fs::write(&cli_file, r#"{"sandbox":{"enabled":true}}"#).unwrap();
    assert_eq!(
        check(&recipe, &["--settings", &cli_file.display().to_string()]),
        ClaudeSandbox::Enabled
    );
    assert_eq!(
        check(&recipe, &["--settings", "does-not-exist.json"]),
        ClaudeSandbox::Unreadable
    );

    // 5. Managed layer (`managed-settings.json` + `managed-settings.d/*.json`),
    // overriding user/project/local and applying even under `--bare` and
    // `--setting-sources ""`.
    std::fs::write(
        managed.join("managed-settings.json"),
        r#"{"sandbox":{"enabled":true}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Enabled);
    assert_eq!(check(&recipe, &["--bare"]), ClaudeSandbox::Enabled);
    assert_eq!(
        check(&recipe, &["--setting-sources", ""]),
        ClaudeSandbox::Enabled
    );
    let drop_ins = managed.join("managed-settings.d");
    std::fs::create_dir_all(&drop_ins).unwrap();
    std::fs::write(
        drop_ins.join("10-disable.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Disabled);
    std::fs::write(
        drop_ins.join("20-enable.json"),
        r#"{"sandbox":{"enabled":true}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Enabled);
    // Dotfiles in managed-settings.d are ignored.
    std::fs::write(
        drop_ins.join(".99-ignore.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Enabled);
    std::fs::remove_dir_all(&drop_ins).unwrap();
    std::fs::remove_file(managed.join("managed-settings.json")).unwrap();

    // 6. Fail-closed cases: any unreadable layer fails closed to `Unreadable`
    // (`Tier::Ask`), even when another layer sets `sandbox.enabled: true`
    // (`Tier::AutoEdit`), keeping layer combination strictly monotonic (#8594).
    // Malformed JSON, non-bool enabled, unknown flag, unknown setting source,
    // non-file entry, relative cwd, and missing HOME all fail closed to
    // Unreadable.
    std::fs::write(project.join(".claude/settings.local.json"), "{broken").unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Unreadable);
    std::fs::write(
        project.join(".claude/settings.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Unreadable);
    std::fs::write(
        project.join(".claude/settings.local.json"),
        r#"{"sandbox":{"enabled":"true"}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Unreadable);
    std::fs::write(
        project.join(".claude/settings.local.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    assert_eq!(
        check(&recipe, &["--unknown-flag"]),
        ClaudeSandbox::Unreadable
    );
    assert_eq!(
        check(&recipe, &["--setting-sources", "bogus"]),
        ClaudeSandbox::Unreadable
    );
    let mut relative = recipe.clone();
    relative.working_directory = std::path::PathBuf::from("relative/project");
    assert_eq!(check(&relative, &[]), ClaudeSandbox::Unreadable);
    let mut no_home = recipe.clone();
    no_home.environment.clear();
    no_home.unset_environment.insert("HOME".into());
    assert_eq!(check(&no_home, &[]), ClaudeSandbox::Unreadable);
    std::fs::remove_file(project.join(".claude/settings.local.json")).unwrap();
    std::fs::create_dir(project.join(".claude/settings.local.json")).unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Unreadable);
    std::fs::remove_dir(project.join(".claude/settings.local.json")).unwrap();

    // 7. Regression checks from security review:
    // - `--bare=false` fails closed (does not skip settings layers).
    assert_eq!(check(&recipe, &["--bare=false"]), ClaudeSandbox::Unreadable);
    // - Relative CLAUDE_CONFIG_DIR + relative cwd under `--setting-sources user`
    //   fails closed instead of reading relative to daemon cwd.
    let mut relative_user = recipe.clone();
    relative_user.working_directory = std::path::PathBuf::from("relative/cwd");
    relative_user.unset_environment.remove("CLAUDE_CONFIG_DIR");
    relative_user
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), ".claude".into());
    assert_eq!(
        check(&relative_user, &["--setting-sources", "user"]),
        ClaudeSandbox::Unreadable
    );
    // - `sandbox: null` and `sandbox: {}` do not false-positive.
    std::fs::write(
        project.join(".claude/settings.local.json"),
        r#"{"sandbox":null}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Disabled);
    std::fs::write(
        project.join(".claude/settings.local.json"),
        r#"{"sandbox":{}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Disabled);
    // - Unreadable lower layer + explicit `false` higher layer stays Unreadable.
    std::fs::write(project.join(".claude/settings.json"), "{broken").unwrap();
    std::fs::write(
        project.join(".claude/settings.local.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Unreadable);
    std::fs::write(project.join(".claude/settings.json"), "{}").unwrap();
    // - Observed CLI: writable local `sandbox.enabled: false` cannot clear user
    //   `sandbox.enabled: true`.
    std::fs::write(
        user_config.join("settings.json"),
        r#"{"sandbox":{"enabled":true}}"#,
    )
    .unwrap();
    std::fs::write(
        project.join(".claude/settings.local.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    assert_eq!(check(&recipe, &[]), ClaudeSandbox::Disabled);
    assert_eq!(check_observed(&recipe, &[]), ClaudeSandbox::Enabled);
    // - Symlinked HOME vs canonicalized project cwd stops ancestor walk at HOME
    //   so `$HOME/.claude/settings.local.json` does not leak into descendants.
    let real_home = directory.path().join("real-home");
    let link_home = directory.path().join("link-home");
    let under_home = real_home.join("work/app");
    std::fs::create_dir_all(real_home.join(".claude")).unwrap();
    std::fs::create_dir_all(under_home.join(".claude")).unwrap();
    std::os::unix::fs::symlink(&real_home, &link_home).unwrap();
    std::fs::write(
        real_home.join(".claude/settings.local.json"),
        r#"{"sandbox":{"enabled":false}}"#,
    )
    .unwrap();
    std::fs::write(
        under_home.join(".claude/settings.json"),
        r#"{"sandbox":{"enabled":true}}"#,
    )
    .unwrap();
    let symlink_recipe = LaunchRecipe {
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: under_home,
        environment: [("HOME".into(), link_home.display().to_string())].into(),
        unset_environment: ["CLAUDE_CONFIG_DIR".into()].into(),
    };
    assert_eq!(check(&symlink_recipe, &[]), ClaudeSandbox::Enabled);
    // - `CLAUDE_CODE_MANAGED_SETTINGS_PATH` override is read, fails closed if
    //   missing, and cannot downgrade a system `managed-settings.json` sandbox.
    let override_managed = directory.path().join("override-managed.json");
    std::fs::write(&override_managed, r#"{"sandbox":{"enabled":true}}"#).unwrap();
    let mut managed_override_recipe = recipe.clone();
    managed_override_recipe.environment.insert(
        "CLAUDE_CODE_MANAGED_SETTINGS_PATH".into(),
        override_managed.display().to_string(),
    );
    assert_eq!(check(&managed_override_recipe, &[]), ClaudeSandbox::Enabled);
    std::fs::write(
        managed.join("managed-settings.json"),
        r#"{"sandbox":{"enabled":true}}"#,
    )
    .unwrap();
    std::fs::write(&override_managed, r#"{"sandbox":{"enabled":false}}"#).unwrap();
    assert_eq!(check(&managed_override_recipe, &[]), ClaudeSandbox::Enabled);
    std::fs::remove_file(managed.join("managed-settings.json")).unwrap();
    std::fs::remove_file(&override_managed).unwrap();
    assert_eq!(
        check(&managed_override_recipe, &[]),
        ClaudeSandbox::Unreadable
    );
}

#[test]
#[cfg(any(feature = "host", feature = "ui"))]
fn managed_claude_accounts_follow_the_current_global_permission_default() {
    let directory = tempfile::tempdir().unwrap();
    let homes = crate::account::home::Homes::at(directory.path().join("accounts"));
    let account = homes.path(Provider::Claude, uuid::Uuid::new_v4());
    let system = directory.path().join("system");
    let project = directory.path().join("project");
    for path in [&account, &system, &project] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(
        system.join("settings.json"),
        r#"{"permissions":{"defaultMode":"auto"}}"#,
    )
    .unwrap();
    let mut recipe = LaunchRecipe {
        unset_environment: ["HOME".into()].into(),
        program: "claude".into(),
        arguments: Vec::new(),
        working_directory: project.clone(),
        environment: [("CLAUDE_CONFIG_DIR".into(), account.display().to_string())].into(),
    };
    let resolve = |recipe: &LaunchRecipe| {
        claude_configured_default_mode_in(recipe, Some(&homes), Some(&system))
    };
    assert_eq!(resolve(&recipe).as_deref(), Some("auto"));
    for settings in [
        r#"{"theme":"dark"}"#,
        r#"{"permissions":{"defaultMode":"plan"}}"#,
        r#"{"permissions":{"defaultMode":"default"}}"#,
        r#"{"permissions":{"defaultMode":"unknown"}}"#,
        r#"{"permissions":{"defaultMode":null}}"#,
        "malformed",
    ] {
        std::fs::write(account.join("settings.json"), settings).unwrap();
        assert_eq!(resolve(&recipe).as_deref(), Some("auto"), "{settings}");
    }
    for (settings, expected) in [
        (
            r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
            Some("bypassPermissions"),
        ),
        (r#"{"permissions":{"defaultMode":"plan"}}"#, Some("plan")),
        (
            r#"{"permissions":{"defaultMode":"default"}}"#,
            Some("manual"),
        ),
        ("{}", Some("manual")),
        (
            r#"{"permissions":{"defaultMode":"unknown"}}"#,
            Some("manual"),
        ),
        ("malformed", Some("manual")),
    ] {
        std::fs::write(system.join("settings.json"), settings).unwrap();
        assert_eq!(resolve(&recipe).as_deref(), expected, "{settings}");
    }
    std::fs::write(
        account.join("settings.json"),
        r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
    )
    .unwrap();
    std::fs::remove_file(system.join("settings.json")).unwrap();
    std::fs::create_dir(system.join("settings.json")).unwrap();
    assert_eq!(resolve(&recipe).as_deref(), Some("manual"));
    std::fs::remove_dir(system.join("settings.json")).unwrap();
    assert_eq!(resolve(&recipe).as_deref(), Some("manual"));
    recipe
        .environment
        .insert("CLAUDE_CODE_PERMISSION_MODE".into(), "auto".into());
    assert_eq!(resolve(&recipe), None);
    recipe
        .unset_environment
        .insert("CLAUDE_CODE_PERMISSION_MODE".into());
    assert_eq!(resolve(&recipe).as_deref(), Some("manual"));
    recipe.environment.remove("CLAUDE_CODE_PERMISSION_MODE");
    recipe
        .unset_environment
        .remove("CLAUDE_CODE_PERMISSION_MODE");
    std::fs::write(
        system.join("settings.json"),
        r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#,
    )
    .unwrap();
    std::fs::write(account.join("settings.json"), "{}").unwrap();
    std::fs::create_dir(project.join(".claude")).unwrap();
    std::fs::write(
        project.join(".claude/settings.local.json"),
        r#"{"permissions":{"defaultMode":"plan"}}"#,
    )
    .unwrap();
    assert_eq!(resolve(&recipe), None);
    std::fs::remove_file(project.join(".claude/settings.local.json")).unwrap();
    recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        directory.path().join("linked").display().to_string(),
    );
    assert_eq!(resolve(&recipe), None);
    let linked = directory.path().join("linked");
    std::fs::create_dir(&linked).unwrap();
    std::fs::write(
        linked.join("settings.json"),
        r#"{"permissions":{"defaultMode":"plan"}}"#,
    )
    .unwrap();
    assert_eq!(resolve(&recipe).as_deref(), Some("plan"));
    recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        homes
            .path(Provider::Codex, uuid::Uuid::new_v4())
            .display()
            .to_string(),
    );
    assert_eq!(resolve(&recipe), None);
}

#[test]
fn any_regular_file_is_attachable_whatever_its_type_or_size() {
    let directory = tempfile::tempdir().unwrap();
    let file = |name: &str, bytes: u64| {
        let path = directory.path().join(name);
        std::fs::File::create(&path)
            .unwrap()
            .set_len(bytes)
            .unwrap();
        path
    };
    let files = [
        (file("shot.PNG", 1024), 1024),
        (file("large.webp", 6 * MIB), 6 * MIB),
        (file("10Gmail121226B (2) (1).xlsx", 9 * 1024), 9 * 1024),
        (file("dump.bin", 21 * MIB), 21 * MIB),
    ];
    for (path, size) in &files {
        assert_eq!(attachable_size(path), Some(*size), "{path:?}");
    }
    // A folder, or a path that is not there, is no file to attach.
    assert_eq!(attachable_size(directory.path()), None);
    assert_eq!(attachable_size(&directory.path().join("missing.png")), None);
}

/// The daemon refuses to checkpoint a conversation whose launch cannot be
/// rebuilt into an exact resume, and a refused checkpoint is what leaves a
/// card with no upgrade lineage to be restored through. A native card that
/// records its conversation in `session_id` and its storage in
/// `--session-dir` has to pass that gate, including for a UUIDv7.
#[test]
fn the_persisted_native_launch_rebuilds_an_exact_resume_for_the_checkpoint() {
    let launch = Launch {
        provider: crate::agent::Provider::Omp,
        recipe: LaunchRecipe {
            unset_environment: Default::default(),
            program: "omp".into(),
            arguments: vec![
                "--session-dir".into(),
                "/home/user/.omp/agent/sessions/native".into(),
            ],
            working_directory: "/home/user".into(),
            environment: Default::default(),
        },
        session_id: Some("01a0ab66-21d6-7065-9fe5-95f302b669e1".into()),
        draft_model: None,
    };
    let recipe = launch
        .terminal_recipe()
        .expect("a native launch naming its conversation is resumable");
    assert_eq!(
        recipe.arguments,
        [
            "--session-dir",
            "/home/user/.omp/agent/sessions/native",
            "--resume",
            "01a0ab66-21d6-7065-9fe5-95f302b669e1",
        ]
    );
}

/// The daemon and the stored card agree on which endpoint a Codex thread
/// listens on, so the claim looks only at the first `--remote`, as the
/// launch itself does, and never re-points an endpoint it did not allocate.
#[test]
fn codex_pane_allocation_preserves_external_endpoints_and_resume_identity() {
    let session = |arguments: &[&str], session_id: Option<&str>| Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: crate::model::TerminalId::new(),
        launch: Launch {
            provider: crate::agent::Provider::Codex,
            recipe: LaunchRecipe {
                unset_environment: Default::default(),
                program: "codex".into(),
                arguments: arguments.iter().map(|&argument| argument.into()).collect(),
                working_directory: "/home/user".into(),
                environment: Default::default(),
            },
            session_id: session_id.map(str::to_owned),
            draft_model: None,
        },
        proof: None,
        terminal: None,
    };

    let root = std::path::Path::new("/daemon-temporary-root");
    let allocator = crate::model::HostSessionProof {
        host_session_id: "daemon".into(),
        boot_id: "boot".into(),
        host_incarnation: "incarnation".into(),
    };
    let mut asked = session(&["--remote", "unix://"], None);
    let unstarted = asked.clone();
    assert!(asked.claim_owned_codex_listener(root, &allocator));
    asked.proof = Some(allocator.clone());
    assert!(asked.owns_codex_listener());
    assert!(unstarted.resolved_to_owned_codex_listener(&asked));
    let mut learned = asked.clone();
    learned.launch.session_id = Some("learned".into());
    assert!(
        unstarted.resolved_to_owned_codex_listener(&learned),
        "a new thread learns its identity as it starts"
    );
    let claimed = asked.clone();
    assert!(
        asked.claim_owned_codex_listener(
            std::path::Path::new("/different-ui-temp-root"),
            &allocator
        ),
        "an owned listener stays claimed"
    );
    assert_eq!(asked, claimed);

    for (arguments, session_id) in [
        (
            &["--remote", "unix:///elsewhere", "--remote", "unix://"][..],
            None,
        ),
        (&["--search"][..], None),
    ] {
        let mut other = session(arguments, session_id);
        let before = other.clone();
        assert!(
            !other.claim_owned_codex_listener(root, &allocator),
            "{arguments:?}"
        );
        assert_eq!(other, before);
    }

    let mut resumed = session(&["--remote", "unix://"], Some("begun"));
    let requested = resumed.clone();
    assert!(!resumed.claim_owned_codex_listener(root, &allocator));
    assert_eq!(
        resumed, requested,
        "a begun bare remote needs launch checks"
    );
    assert!(resumed.claim_owned_codex_listener_for_unserved_thread(root, &allocator));
    resumed.proof = Some(allocator.clone());
    assert!(resumed.owns_codex_listener());
    assert!(requested.resolved_to_owned_codex_listener(&resumed));
    let mut changed = resumed.clone();
    changed.launch.session_id = Some("another-conversation".into());
    assert!(!requested.resolved_to_owned_codex_listener(&changed));
    let mut resumed = session(&["--remote=unix://"], Some("begun"));
    let requested = resumed.clone();
    assert!(!resumed.claim_owned_codex_listener(root, &allocator));
    assert_eq!(
        resumed, requested,
        "a begun bare remote needs launch checks"
    );
    assert!(resumed.claim_owned_codex_listener_for_unserved_thread(root, &allocator));
    resumed.proof = Some(allocator.clone());
    assert!(resumed.owns_codex_listener());
    assert!(requested.resolved_to_owned_codex_listener(&resumed));

    // Reopened from history, a thread nothing serves takes a listener of
    // its own only when the daemon asks on its behalf, and only in place
    // of the shared daemon its bare remote names.
    let mut reopened = session(&["resume", "begun", "--remote", "unix://"], Some("begun"));
    let saved = reopened.clone();
    assert!(reopened.claim_owned_codex_listener_for_unserved_thread(root, &allocator));
    reopened.proof = Some(allocator.clone());
    assert!(reopened.owns_codex_listener());
    assert!(saved.resolved_to_owned_codex_listener(&reopened));
    let mut renamed = reopened.clone();
    renamed.launch.session_id = Some("other".into());
    assert!(!saved.resolved_to_owned_codex_listener(&renamed));
    for (arguments, session_id) in [
        (&["--remote", "unix://"][..], None),
        (&["--remote", "unix:///shared/elsewhere"][..], Some("begun")),
        (&["--search"][..], None),
    ] {
        let mut other = session(arguments, session_id);
        let before = other.clone();
        assert!(
            !other.claim_owned_codex_listener_for_unserved_thread(root, &allocator),
            "{arguments:?}"
        );
        assert_eq!(other, before);
    }

    // A thread begun by hand in a terminal names no server, which means the
    // shared daemon too.
    let mut by_hand = session(&["resume", "begun", "--search"], Some("begun"));
    let saved = by_hand.clone();
    assert!(!by_hand.claim_owned_codex_listener(root, &allocator));
    assert_eq!(by_hand, saved);
    assert!(by_hand.claim_owned_codex_listener_for_unserved_thread(root, &allocator));
    by_hand.proof = Some(allocator.clone());
    assert!(by_hand.owns_codex_listener());
    assert!(saved.resolved_to_owned_codex_listener(&by_hand));
    let mut changed = by_hand.clone();
    changed.launch.recipe.arguments.remove(2);
    assert!(!saved.resolved_to_owned_codex_listener(&changed));

    // Proof rotation does not rewrite the allocator or the saved endpoint.
    let mut restored: Session =
        serde_json::from_str(&serde_json::to_string(&asked).unwrap()).unwrap();
    restored.proof.as_mut().unwrap().host_incarnation = "replacement".into();
    assert!(restored.owns_codex_listener());
    assert_eq!(restored.owned_codex_listener, claimed.owned_codex_listener);

    // Legacy descriptors retain their exact recipe, but the path suffix
    // alone supplies no ownership evidence to an unrelated reader.
    let mut legacy = serde_json::to_value(&asked).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("owned_codex_listener");
    let mut legacy: Session = serde_json::from_value(legacy).unwrap();
    assert!(!legacy.owns_codex_listener());
    assert!(
        !legacy.claim_owned_codex_listener(std::path::Path::new("/unrelated-root"), &allocator)
    );
    assert_eq!(legacy.launch.recipe, asked.launch.recipe);
    assert!(legacy.claim_owned_codex_listener(root, &allocator));

    let mut unrelated = asked.clone();
    unrelated.launch.recipe.arguments[1] = format!(
        "unix:///unrelated/cagents-codex-{}/control.sock",
        unrelated.id
    );
    assert!(!unrelated.owns_codex_listener());
    assert!(!unstarted.resolved_to_owned_codex_listener(&unrelated));
    unrelated = asked.clone();
    unrelated
        .owned_codex_listener
        .as_mut()
        .unwrap()
        .allocator
        .host_incarnation = "".into();
    assert!(!unrelated.owns_codex_listener());
}

#[test]
fn only_a_goal_command_that_starts_nothing_leaves_codex_at_rest() {
    for text in ["/goal", "/goal pause", " /GOAL  Clear "] {
        assert!(super::rests_codex_goal(text), "{text}");
    }
    for text in [
        "/goal resume",
        "/goal pause it",
        "/goals",
        "/ goal",
        "goal pause",
    ] {
        assert!(!super::rests_codex_goal(text), "{text}");
    }
}

#[test]
fn displayed_field_keys_prefer_unique_short_labels_and_fall_back_to_ids() {
    let field = |id: &str, label: &str| Field {
        id: id.into(),
        label: label.into(),
        description: String::new(),
        choices: Vec::new(),
        multiple: false,
        secret: false,
        initial: String::new(),
        choices_only: false,
    };
    let request = Request {
        kind: RequestKind::Question,
        id: "req-1".into(),
        title: "Questions".into(),
        description: String::new(),
        fields: vec![
            field("Which style should it use?", "Style"),
            field("engine", "Engine"),
            field("Which header?", "Area"),
            field("Which footer?", "Area"),
            field("a=b", "Equation"),
            field("mode", "Mode"),
            field("Which mode?", "Mode"),
            field("Need a value?", "bad=label"),
            field("Need another?", "bad\nlabel"),
        ],
        actions: Vec::new(),
        subject: None,
    };
    let keys: Vec<(&str, bool)> = request
        .displayed_field_keys()
        .map(|(_, key, used_label)| (key, used_label))
        .collect();
    assert_eq!(
        keys,
        vec![
            ("Style", true),
            ("engine", false),
            ("Which header?", false),
            ("Which footer?", false),
            ("Equation", true),
            ("mode", false),
            ("Which mode?", false),
            ("Need a value?", false),
            ("Need another?", false),
        ]
    );
}

/// Of what waited, only a message known to be all another's isn't the person's.
/// What they sent from a shell of theirs is, without the lines around it.
#[test]
fn a_waiting_message_is_anothers_only_when_all_of_it_is_known_to_be() {
    use super::QueuedMessage;
    use crate::agent_execution::mailbox::{Party, TaskFrame, owner_frame};
    let words = |text: String| {
        let message = QueuedMessage::new("queued".into(), text);
        message.persons_text().map(std::borrow::Cow::into_owned)
    };
    let session = Party {
        session: Some(crate::model::TerminalId::new()),
        title: Some("you".into()),
        ..Party::user()
    };
    for frame in [TaskFrame::Short, TaskFrame::Earlier] {
        let from = |from: &Party, body: &str| format!("{}]", owner_frame(from, body, frame));
        let sent = from(&session, "Go on");
        assert_eq!(words(sent.clone()), None);
        assert_eq!(
            words(from(&Party::user(), "Go on\n\nThen stop")).as_deref(),
            Some("Go on\n\nThen stop")
        );
        let away = Party {
            device: Some("laptop".into()),
            ..Party::user()
        };
        assert_eq!(words(from(&away, "Go on")), None, "only its word for it");

        // A paste too long to be listed whole can end in the person's question.
        let long = from(&session, &"x".repeat(QueuedMessage::PREVIEW_BYTES));
        let cut = QueuedMessage::new("queued".into(), format!("{long}\nWhat is this?"));
        assert!(cut.cut_text().is_some() && !cut.sent_by_others());

        let mut with_file = QueuedMessage::new("queued".into(), sent.clone());
        with_file.attachments = vec![super::Attachment::file("/work/plan.txt")];
        assert_eq!(with_file.persons_text().as_deref(), Some(sent.as_str()));
    }
}

#[test]
fn local_times_are_the_ones_the_computers_clock_shows() {
    // Two years of every hour and a half, so each change of the clocks and a
    // leap day are among them, and a few times long past.
    let days = (1_790_000_000..1_853_000_000).step_by(5_400);
    for at in days.chain([0, -1, 951_782_400]) {
        let seconds: libc::time_t = at;
        // SAFETY: a zeroed `tm` is valid, and `localtime_r` only writes to it.
        let mut shown: libc::tm = unsafe { std::mem::zeroed() };
        assert!(!unsafe { libc::localtime_r(&seconds, &mut shown) }.is_null());
        let time = local_time(at).expect("a time within the calendar");
        assert_eq!(
            (time.year, time.day_of_year, time.weekday as i32),
            (shown.tm_year, shown.tm_yday, shown.tm_wday),
            "{at}"
        );
        assert_eq!(
            (time.month as i32, time.day, time.hour, time.minute),
            (shown.tm_mon, shown.tm_mday, shown.tm_hour, shown.tm_min),
            "{at}"
        );
    }
    assert!(local_time(i64::MAX).is_none());
}
