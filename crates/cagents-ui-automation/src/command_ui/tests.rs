use super::*;
use crate::commands::RoutingReason;
use std::{collections::BTreeMap, sync::Arc};

fn definition(name: &str) -> Definition {
    Definition {
        name: name.into(),
        description: String::new(),
        accepts: Accepts::PullRequest,
        prompt: "Review {{pr.url}}".into(),
        input_label: None,
        variants: vec![Variant {
            provider: Provider::Claude,
            model: None,
            reasoning_effort: None,
            permission_mode: None,
        }],
        accounts: Accounts::Auto,
        session: Session::Foreground,
    }
}

fn command(name: &str, revision: u64) -> Command {
    Command {
        id: Uuid::from_u128(7),
        revision,
        definition: definition(name),
        created_by: CreatedBy::User,
    }
}

fn reply(state: &mut State, effect: Option<Effect>, response: Response) -> Option<Effect> {
    let Some(Effect::Request { sequence, .. }) = effect else {
        panic!("expected a request");
    };
    state.update(Action::Received {
        sequence,
        result: Arc::new(Ok(response)),
    })
}

/// The request an effect sends, if it sends one.
fn requested(effect: &Option<Effect>) -> Option<&Request> {
    match effect {
        Some(Effect::Request { request, .. }) => Some(request),
        _ => None,
    }
}

fn sent(effect: Option<Effect>) -> Request {
    match effect {
        Some(Effect::Request { request, .. }) => *request,
        _ => panic!("expected a request"),
    }
}

/// A command opened from the list is read, then its history.
fn open(state: &mut State, command: Command) {
    let effect = state.update(Action::Select(command.id));
    let history = reply(state, effect, Response::Command(Box::new(command)));
    assert!(matches!(requested(&history), Some(Request::History { .. })));
    reply(state, history, Response::History(Vec::new()));
}

fn type_name(state: &mut State, name: &str) {
    state.update(Action::Field(Field::Name, name.into()));
}

#[test]
fn a_new_command_saves_as_a_create_with_automatic_accounts() {
    let mut state = State::default();
    assert!(matches!(state.start_new(), Some(Effect::Focus(_))));
    type_name(&mut state, "Review PR");
    state.update(Action::Accepts(1));
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new("Review {{pr.url}}".into())),
    )));
    let Request::Create { definition, .. } = sent(state.update(Action::Save)) else {
        panic!("a new command saves as a create");
    };
    assert_eq!(definition.name, "Review PR");
    assert_eq!(definition.accepts, Accepts::PullRequest);
    assert_eq!(definition.accounts, Accounts::Auto);
    assert_eq!(definition.variants[0].provider, Provider::Claude);
    assert_eq!(definition.session, Session::Foreground);
}

#[test]
fn a_draft_the_daemon_would_refuse_says_why_without_sending() {
    let mut state = State::default();
    state.start_new();
    assert!(state.update(Action::Save).is_none());
    assert_eq!(state.error.as_deref(), Some("Name the command"));

    type_name(&mut state, "Triage");
    state.update(Action::Automatic(false));
    assert!(state.update(Action::Save).is_none());
    assert!(
        state
            .error
            .as_deref()
            .unwrap()
            .contains("Choose at least one account")
    );

    state.update(Action::Automatic(true));
    state.update(Action::AsksForInput(true));
    assert!(state.update(Action::Save).is_none());
    assert!(
        state
            .error
            .as_deref()
            .unwrap()
            .contains("Say what the command asks for")
    );
}

#[test]
fn a_placeholder_the_command_cannot_fill_is_refused_by_the_template_check() {
    let mut state = State::default();
    state.start_new();
    type_name(&mut state, "Triage");
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new("Look at {{pr.url}}".into())),
    )));
    // Accepts nothing, so there is no pull request to name.
    assert!(state.update(Action::Save).is_none());
    assert!(state.error.is_some());
}

#[test]
fn the_first_provider_is_one_that_is_turned_on() {
    let mut state = State::default();
    state.set_choices(
        Vec::new(),
        Models::default(),
        BTreeSet::from([Provider::Claude]),
    );
    state.start_new();
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.variants[0].provider(), Provider::Codex);
}

#[test]
fn providers_are_tried_in_the_order_listed_and_can_be_reordered() {
    let mut state = State::default();
    state.start_new();
    type_name(&mut state, "Ask");
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new("Summarize {{project}}".into())),
    )));
    let providers = |state: &State| -> Vec<Provider> {
        let draft = state.draft.as_ref().unwrap();
        draft.variants.iter().map(VariantDraft::provider).collect()
    };
    state.update(Action::AddVariant);
    assert_eq!(providers(&state), [Provider::Claude, Provider::Codex]);
    // The last provider cannot be removed.
    state.update(Action::RemoveVariant(0));
    state.update(Action::RemoveVariant(0));
    assert_eq!(providers(&state), [Provider::Codex]);

    state.update(Action::AddVariant);
    state.update(Action::RaiseVariant(1));
    assert_eq!(providers(&state), [Provider::Claude, Provider::Codex]);
    let Request::Create { definition, .. } = sent(state.update(Action::Save)) else {
        panic!("saves");
    };
    let saved: Vec<_> = definition.variants.iter().map(|v| v.provider).collect();
    assert_eq!(saved, [Provider::Claude, Provider::Codex]);
}

#[test]
fn leaving_a_changed_draft_asks_first_and_an_unchanged_one_does_not() {
    let mut state = State::default();
    state.start_new();
    state.update(Action::CancelEdit);
    assert!(state.draft.is_none());

    state.start_new();
    type_name(&mut state, "Half written");
    assert!(state.has_draft());
    let asked = state.update(Action::Select(Uuid::from_u128(3)));
    assert!(state.discarding.is_some());
    assert!(state.draft.is_some());
    assert!(
        matches!(asked, Some(Effect::Focus(id)) if id == keep_editing_id()),
        "the question takes focus, wherever the editor is scrolled"
    );
    assert!(state.discard_bar().is_some());
    state.update(Action::KeepDraft);
    assert!(state.discarding.is_none());
    state.update(Action::CancelEdit);
    state.update(Action::DiscardDraft);
    assert!(state.draft.is_none());

    // Discard goes where the reader asked to go.
    state.start_new();
    type_name(&mut state, "Half written");
    state.update(Action::Select(Uuid::from_u128(3)));
    let Request::Show { id } = sent(state.update(Action::DiscardDraft)) else {
        panic!("Discard opens the command asked for");
    };
    assert_eq!(id, Uuid::from_u128(3));
    assert!(state.draft.is_none() && state.discarding.is_none());
}

#[test]
fn a_changed_draft_holds_the_window_close_until_saved_or_discarded() {
    let mut state = State::default();
    state.start_new();
    assert!(state.draft_close_blocker().is_none(), "nothing typed yet");
    type_name(&mut state, "Half written");
    assert!(state.draft_close_blocker().is_some());
    assert!(state.discard_draft_before_close());
    assert!(state.draft_close_blocker().is_none());
}

#[test]
fn editing_saves_against_the_revision_read_and_reopens_unchanged() {
    let mut state = State::default();
    open(&mut state, command("Review", 4));
    state.update(Action::Edit);
    assert!(!state.has_draft(), "an untouched edit is not a change");
    type_name(&mut state, "Review carefully");
    let Request::Edit { id, revision, .. } = sent(state.update(Action::Save)) else {
        panic!("an edit saves as an edit");
    };
    assert_eq!((id, revision), (Uuid::from_u128(7), 4));
}

/// A command saved elsewhere meanwhile isn't replaced unasked, however often
/// Save is pressed, and what was written is still there to replace it with.
#[test]
fn an_edit_of_a_command_changed_elsewhere_can_be_saved_over_it() {
    let mut state = State::default();
    open(&mut state, command("Review PR", 3));
    state.update(Action::Edit);
    type_name(&mut state, "Mine");
    let save = state.update(Action::Save);
    let Some(&Request::Edit { request: first, .. }) = requested(&save) else {
        panic!("an edit saves as an edit");
    };
    let read = reply(
        &mut state,
        save,
        Response::Refused(RunError::CommandChanged {
            current_revision: 4,
        }),
    );
    assert!(matches!(requested(&read), Some(Request::Show { .. })));
    reply(
        &mut state,
        read,
        Response::Command(Box::new(command("Theirs", 4))),
    );
    assert!(state.changed_bar().is_some());
    assert!(state.update(Action::Save).is_none());
    // Working on doesn't put the question away.
    state.update(Action::Background(true));
    assert!(state.changed_bar().is_some());
    assert!(state.has_draft());
    assert!(matches!(
        sent(state.update(Action::SaveOver)),
        Request::Edit { request, revision: 4, definition, .. }
            if request != first && definition.name == "Mine"
    ));
}

#[test]
fn a_late_reply_to_an_earlier_choice_is_ignored() {
    let mut state = State::default();
    let first = state.update(Action::Select(Uuid::from_u128(1)));
    let Some(Effect::Request { sequence, .. }) = first else {
        panic!()
    };
    state.update(Action::Select(Uuid::from_u128(7)));
    state.update(Action::Received {
        sequence,
        result: Arc::new(Ok(Response::Command(Box::new(command("Stale", 1))))),
    });
    assert!(matches!(state.open, Open::Reading(id) if id == Uuid::from_u128(7)));
}

#[test]
fn a_changed_revision_in_the_list_rereads_the_open_command() {
    let mut state = State::default();
    open(&mut state, command("Review", 1));
    let mut row = summary(&command("Review", 1));
    assert!(state.set_catalog(&[row.clone()], Catalog::Read).is_none());
    row.revision = 2;
    assert!(matches!(
        requested(&state.set_catalog(&[row], Catalog::Read)),
        Some(Request::Show { .. })
    ));
}

#[test]
fn a_command_removed_elsewhere_closes_with_a_notice() {
    let mut state = State::default();
    open(&mut state, command("Review", 1));
    assert!(state.set_catalog(&[], Catalog::Read).is_none());
    assert!(matches!(state.open, Open::Nothing));
    assert_eq!(state.notice.as_deref(), Some("That command was removed."));
}

#[test]
fn removing_asks_to_confirm_and_sends_the_revision_read() {
    let mut state = State::default();
    open(&mut state, command("Review", 3));
    assert!(matches!(
        state.update(Action::Remove),
        Some(Effect::Focus(_))
    ));
    assert!(state.removing);
    let effect = state.update(Action::ConfirmRemove);
    assert!(matches!(
        requested(&effect),
        Some(Request::Remove { revision: 3, .. })
    ));
    // Controls hold while the change is in flight.
    assert!(state.update(Action::Edit).is_none());
    assert!(state.draft.is_none());
    reply(&mut state, effect, Response::Removed);
    assert!(matches!(state.open, Open::Nothing));
}

#[test]
fn run_hands_the_open_command_to_the_palette() {
    let mut state = State::default();
    open(&mut state, command("Review", 1));
    assert!(matches!(
        state.update(Action::Run),
        Some(Effect::Run(command)) if command.definition.name == "Review"
    ));
}

#[test]
fn a_refused_read_says_why_and_leaves_nothing_open() {
    let mut state = State::default();
    let effect = state.update(Action::Select(Uuid::from_u128(7)));
    reply(
        &mut state,
        effect,
        Response::Refused(crate::commands::RunError::CommandUnavailable {
            command: Uuid::from_u128(7),
        }),
    );
    assert!(matches!(state.open, Open::Nothing));
    assert!(state.error.is_some());
}

#[test]
fn routing_names_the_account_and_why_it_was_chosen() {
    let account: AccountId = "codex/system".parse().unwrap();
    let decision = RoutingDecision {
        provider: Provider::Codex,
        account: account.clone(),
        model: Some("gpt-5".into()),
        reason: RoutingReason::PaceSurplus {
            remaining_basis_points: 6_000,
            window_remaining_basis_points: 2_500,
            in_flight_debit_basis_points: 0,
            reset_ms: Some(0),
        },
        effort: None,
        variant_index: 0,
        window: None,
        refused: Vec::new(),
    };
    let models = Models {
        latest: BTreeMap::from([(
            Provider::Codex,
            vec![crate::chat::Model {
                id: "gpt-5".into(),
                label: "GPT-5".into(),
                reasoning: vec!["xhigh".into()],
            }],
        )]),
        accounts: BTreeMap::new(),
    };
    assert_eq!(
        routing_line(&decision, "Work", &models),
        "Codex · Work · GPT-5 — most usage to spare: 60% left with 25% of its window to go"
    );
    let with_effort = RoutingDecision {
        effort: Some("xhigh".into()),
        ..decision.clone()
    };
    assert_eq!(
        routing_line(&with_effort, "Work", &models),
        "Codex · Work · GPT-5 · Extra high effort — most usage to spare: 60% left with 25% of its window to go"
    );
    let capacity = |safe, risk_basis_points| RoutingDecision {
        reason: RoutingReason::Capacity {
            remaining_basis_points: 3_500,
            committed_basis_points: 1_200,
            risk_basis_points,
            risk_window: crate::account::routing::ScoredWindow::Session,
            safe,
            reset_ms: Some(0),
        },
        ..decision.clone()
    };
    // A safe account's own small chance of running out is not news.
    assert_eq!(
        routing_line(&capacity(true, 1_400), "Work", &models),
        "Codex · Work · GPT-5 — most of its usage limit likely to go unused: 35% left, about 12% expected for work in progress"
    );
    assert_eq!(
        routing_line(&capacity(false, 4_000), "Work", &models),
        "Codex · Work · GPT-5 — every account may run out; this one stalls the least work: 35% left, about 12% expected for work in progress, 40% likely to run out before the session usage limit resets"
    );
    // An account the window does not list is never named by its ID.
    let other: AccountId = format!("claude/{}", Uuid::from_u128(9)).parse().unwrap();
    let label = account_label(&[], &other);
    assert!(!label.contains(&Uuid::from_u128(9).to_string()), "{label}");
    assert_eq!(account_label(&[], &account), "Codex's own login");
}

/// #3424: iced's own responsive wrapper offers nothing to assistive
/// technology, which hid the whole pane from it.
#[test]
fn the_commands_pane_is_in_the_accessibility_tree() {
    let names = names(&State::default());
    assert!(names.iter().any(|name| name == "New command"), "{names:?}");
}

/// #7962: in a pane beside a chat, the title and New
/// command keep their room rather than run past the pane's edge.
#[test]
fn every_header_control_stays_whole_inside_a_narrow_pane() {
    let state = State::default();
    let names = crate::ui_controls::accessibility_probe::assert_controls_whole_at(
        |width| state.header(width),
        1200.0,
        &[900.0, 360.0, 285.0, 220.0],
    );
    assert!(
        names.iter().any(|name| name.starts_with("New command")),
        "{names:?}"
    );
}

#[test]
fn selecting_a_command_proposal_delegates_to_shared_review_and_preserves_drafts() {
    let mut state = State::default();
    let id = Uuid::from_u128(42);
    let summary = crate::commands::ProposalSummary {
        id,
        revision: 3,
        owner: crate::agent_execution::Lineage(crate::model::TerminalId::new()),
        change: crate::commands::Change::Create,
        name: "Release check".into(),
        state: crate::proposals::ProposalState::Pending,
    };
    state.set_proposals(std::slice::from_ref(&summary));
    // Reviewing a proposal via the shared modal does not clobber an active draft.
    state.start_new();
    type_name(&mut state, "Unsaved work");
    assert!(state.has_draft());
    assert!(matches!(
        state.update(Action::SelectProposal(id)),
        Some(Effect::ReviewProposal {
            id: reviewed,
            revision: 3,
        }) if reviewed == id
    ));
    assert!(state.has_draft());
    assert!(state.discarding.is_none());
    assert!(
        state
            .update(Action::SelectProposal(Uuid::from_u128(99)))
            .is_none()
    );
}

fn run(subject: Option<crate::commands::Subject>, input: Option<&str>) -> RunSummary {
    RunSummary {
        id: crate::model::RunId::new(),
        agent: AgentId::new(),
        provenance: crate::commands::CommandRun {
            command: Uuid::from_u128(7),
            revision: 1,
            hook: None,
            cause_chain: Default::default(),
        },
        origin: crate::agent_execution::Origin::User,
        subject,
        input: input.map(str::to_owned),
        // A Git project is recorded by its key.
        project: "/work/app/.git".into(),
        session: Session::Foreground,
        routing: None,
        accepted_ms: 1,
        state: crate::agent_execution::State::Succeeded,
        waits: None,
        slots: None,
        unlisted: None,
    }
}

/// The names of what `state` draws at a pane's usual size.
fn names(state: &State) -> Vec<String> {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};

    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut element = state.view(Some(&[]));
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(900.0, 1600.0)),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect()
}

#[test]
fn editing_from_the_palette_reads_the_command_then_opens_its_editor() {
    let mut state = State::default();
    let id = Uuid::from_u128(7);
    let effect = state.edit_saved(id);
    assert!(state.draft.is_none(), "nothing to edit until it is read");
    let focus = reply(
        &mut state,
        effect,
        Response::Command(Box::new(command("Review", 3))),
    );
    assert!(matches!(focus, Some(Effect::Focus(_))));
    assert_eq!(state.draft.as_ref().unwrap().base, Some((id, 3)));
    // Asked for again, what was typed stays.
    type_name(&mut state, "Review PR");
    assert!(matches!(state.edit_saved(id), Some(Effect::Focus(_))));
    assert_eq!(state.draft.as_ref().unwrap().name, "Review PR");
    // Another command waits for an answer about these changes, unless this
    // one is asked for again.
    let other = Uuid::from_u128(8);
    state.edit_saved(other);
    assert!(state.discarding.is_some());
    state.edit_saved(id);
    assert!(state.discarding.is_none());
    state.edit_saved(other);
    let read = state.update(Action::DiscardDraft);
    assert!(matches!(requested(&read), Some(Request::Show { id }) if *id == other));
    // The page behind an editor opened this way reads its runs when shown.
    let effect = state.edit_saved(id);
    reply(
        &mut state,
        effect,
        Response::Command(Box::new(command("Review", 3))),
    );
    let history = state.update(Action::CancelEdit);
    assert!(matches!(requested(&history), Some(Request::History { .. })));

    // One that changed elsewhere meanwhile is read again instead.
    let effect = state.edit_saved(id);
    reply(
        &mut state,
        effect,
        Response::Command(Box::new(command("Review", 3))),
    );
    state.set_catalog(&[summary(&command("Review", 4))], Catalog::Read);
    let read = state.update(Action::CancelEdit);
    assert!(matches!(requested(&read), Some(Request::Show { .. })));
}

/// A command keeps the permissions it was saved with until others are chosen.
#[test]
fn permissions_are_chosen_by_name_and_a_saved_one_is_kept() {
    let mut state = State::default();
    let mut saved = command("Review", 3);
    saved.definition.variants[0].permission_mode = Some("ownMode".into());
    let id = saved.id;
    let effect = state.edit_saved(id);
    reply(&mut state, effect, Response::Command(Box::new(saved)));
    let draft = state.draft.as_ref().unwrap();
    let choices = draft.permission_choices(&draft.variants[0]);
    assert_eq!(choices[0], "", "the agent's own default is offered first");
    assert_eq!(choices.last().unwrap(), "ownMode");
    assert!(choices.contains(&"acceptEdits".to_owned()));
    let mode = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        draft
            .definition(&state.models, &state.accounts)
            .unwrap()
            .variants[0]
            .permission_mode
            .clone()
    };
    assert_eq!(mode(&state).as_deref(), Some("ownMode"));
    state.update(Action::VariantPermission(0, "acceptEdits".into()));
    assert_eq!(mode(&state).as_deref(), Some("acceptEdits"));
    let draft = state.draft.as_ref().unwrap();
    assert!(
        draft
            .permission_choices(&draft.variants[0])
            .contains(&"ownMode".to_owned()),
        "what was saved can be chosen again"
    );
}

/// Each agent's models are asked for as it is added, once; and one chosen
/// before they are known stays chosen.
#[test]
fn a_command_form_asks_for_the_models_of_each_agent() {
    let mut state = State::default();
    let mut saved = command("Review PR", 3);
    saved.definition.variants[0].model = Some("some-model".into());
    saved.definition.variants[0].reasoning_effort = Some("high".into());
    open(&mut state, saved.clone());
    assert!(state.models_to_read().is_empty(), "no form is open");
    state.update(Action::Edit);
    let first = state.models_to_read();
    assert_eq!(first, [(saved.definition.variants[0].provider, None)]);
    assert!(state.models_to_read().is_empty());
    state.update(Action::AddVariant);
    assert_eq!(state.models_to_read().len(), 1);
    state.update(Action::RemoveVariant(1));

    let draft = state.draft.as_ref().unwrap();
    let launch = &draft.variants[0].launch;
    let (offered, _, selected) = launch.model_options(&[], |id| id.into());
    assert_eq!(offered, ["Default", "some-model", "Another model"]);
    assert_eq!(selected, 1);
    let kept = draft.definition(&state.models, &state.accounts).unwrap();
    assert_eq!(kept.variants, saved.definition.variants);
}

/// A form opened on a command that runs Claude's `listed` model, which offers
/// only the medium effort, at `effort`.
fn editing_effort(model: Option<&str>, effort: Option<&str>) -> State {
    let mut state = State::default();
    let listed = crate::chat::Model {
        id: "listed".into(),
        label: "Listed".into(),
        reasoning: vec!["medium".into()],
    };
    state.set_models(Models {
        latest: BTreeMap::from([(Provider::Claude, vec![listed])]),
        accounts: BTreeMap::new(),
    });
    let mut saved = command("Review", 3);
    saved.definition.variants[0].model = model.map(Into::into);
    saved.definition.variants[0].reasoning_effort = effort.map(Into::into);
    open(&mut state, saved);
    state.update(Action::Edit);
    state
}

fn drafted_effort(state: &State) -> Result<Option<String>, String> {
    let draft = state.draft.as_ref().unwrap();
    draft
        .definition(&state.models, &state.accounts)
        .map(|definition| definition.variants[0].reasoning_effort.clone())
}

#[test]
fn a_command_asks_for_the_id_of_another_model() {
    let mut state = editing_effort(None, None);
    state.update(Action::VariantModel(0, ModelChoice::Custom));
    let error = drafted_effort(&state).unwrap_err();
    assert!(error.contains("Enter the model’s ID"), "{error}");
    state.update(Action::VariantModelId(0, "future".into()));
    assert_eq!(drafted_effort(&state), Ok(None));
}

/// A command saved with an effort its model no longer lists can still be
/// changed otherwise, until the agent runs on another account.
#[test]
fn a_command_keeps_its_saved_effort_on_the_same_accounts() {
    let mut state = editing_effort(Some("listed"), Some("low"));
    type_name(&mut state, "Renamed");
    state.update(Action::VariantModel(
        0,
        ModelChoice::Listed("listed".into()),
    ));
    assert_eq!(drafted_effort(&state), Ok(Some("low".into())));

    state.update(Action::VariantEffort(0, Some("max".into())));
    let error = drafted_effort(&state).unwrap_err();
    assert!(error.contains("Listed doesn’t offer Max"), "{error}");
    state.update(Action::VariantEffort(0, Some("low".into())));

    // An account of another provider changes nothing for this one.
    let account = |provider| crate::account::Account::system(provider).id();
    state.update(Action::Automatic(false));
    state.update(Action::PinAccount(account(Provider::Codex), true));
    assert_eq!(drafted_effort(&state), Ok(Some("low".into())));
    state.update(Action::PinAccount(account(Provider::Claude), true));
    let error = drafted_effort(&state).unwrap_err();
    assert!(error.contains("Listed doesn’t offer Low"), "{error}");
    // Nor do two of its accounts leave it where it was.
    let second = "claude/6f0a5e54-6b0c-4a5c-9a7e-0f8f2f1f7a11";
    state.update(Action::PinAccount(second.parse().unwrap(), true));
    assert!(drafted_effort(&state).is_err());
    state.update(Action::Automatic(true));
    assert_eq!(drafted_effort(&state), Ok(Some("low".into())));

    let mut state = editing_effort(None, Some("high"));
    state.update(Action::VariantModel(0, ModelChoice::Default));
    assert_eq!(drafted_effort(&state), Ok(Some("high".into())));
}

/// A command moved to other accounts keeps its effort only where each of them
/// lists it, whatever its provider listed last. The refusal names the account,
/// and only what they all offer can be chosen.
#[test]
fn a_moved_command_checks_its_effort_on_each_chosen_account() {
    let mut state = editing_effort(Some("listed"), Some("high"));
    let account = |key: u128, label: &str| AccountChoice {
        id: format!("claude/{}", Uuid::from_u128(key)).parse().unwrap(),
        label: label.into(),
        provider: Provider::Claude,
        new_chats: false,
        left: None,
    };
    let [work, home, new] = [account(1, "Work"), account(2, "Home"), account(3, "New")];
    state.accounts = vec![work.clone(), home.clone(), new.clone()];
    let mut models = state.models.clone();
    let lists = |efforts: &[&str]| {
        vec![crate::chat::Model {
            id: "listed".into(),
            label: "Listed".into(),
            reasoning: efforts.iter().map(|effort| (*effort).into()).collect(),
        }]
    };
    models.latest = BTreeMap::from([(Provider::Claude, lists(&["low", "high"]))]);
    models.accounts = BTreeMap::from([
        (work.id.clone(), lists(&["low", "medium", "high"])),
        (home.id.clone(), lists(&["medium", "low"])),
    ]);
    state.set_models(models);
    state.models_to_read();
    state.update(Action::Automatic(false));
    for account in [&work, &home, &new] {
        state.update(Action::PinAccount(account.id.clone(), true));
    }
    let asked: Vec<_> = state
        .models_to_read()
        .into_iter()
        .filter_map(|(_, account)| account)
        .collect();
    assert_eq!(asked, [work.id.clone(), home.id.clone(), new.id.clone()]);
    assert_eq!(
        drafted_effort(&state).unwrap_err(),
        "Listed doesn’t offer High effort on Home. Choose another, or Default."
    );
    let offered = |state: &State| {
        let draft = state.draft.as_ref().unwrap();
        let accounts = draft.accounts(Provider::Claude);
        let models = state.models.shared(Provider::Claude, &accounts);
        draft.variants[0].launch.efforts(&models)
    };
    assert_eq!(offered(&state), ["low", "medium", "high"], "it is saved so");
    state.update(Action::VariantEffort(0, Some("low".into())));
    assert_eq!(offered(&state), ["low", "medium"]);
    assert_eq!(drafted_effort(&state), Ok(Some("low".into())));

    // One whose list isn't known refuses nothing beside one that takes it.
    state.update(Action::VariantEffort(0, Some("high".into())));
    state.update(Action::PinAccount(home.id, false));
    assert_eq!(drafted_effort(&state), Ok(Some("high".into())));
}

/// Its account may not list a run's effort, which its row says in full.
#[test]
fn a_past_run_says_when_its_account_did_not_list_its_effort() {
    const NOTE: &str = "Codex doesn't list high effort for gpt, so the agent may run at another. It lists: low, medium.";
    let mut noted = run(None, None);
    noted.unlisted = Some(NOTE.into());
    let mut state = State::default();
    let effect = state.update(Action::Select(Uuid::from_u128(7)));
    let history = reply(
        &mut state,
        effect,
        Response::Command(Box::new(command("Review", 3))),
    );
    reply(
        &mut state,
        history,
        Response::History(vec![noted, run(None, None)]),
    );
    let said = texts(&state, 900.0);
    assert_eq!(
        said.iter().filter(|text| *text == NOTE).count(),
        1,
        "{said:?}"
    );
}

#[test]
fn a_past_run_says_what_it_ran_on_and_opens_its_agent() {
    let subject = crate::commands::Subject {
        kind: crate::commands::SubjectKind::Issue,
        repository: None,
        number: 12,
    };
    let runs = vec![
        run(Some(subject), Some("Only the tests")),
        run(None, Some("\n Only the tests\nand nothing else")),
        run(None, None),
    ];
    assert_eq!(
        runs.iter().map(run_label).collect::<Vec<_>>(),
        ["Issue #12", "Only the tests", "app"]
    );
    let agent = runs[0].agent;
    let mut state = State::default();
    let effect = state.update(Action::Select(Uuid::from_u128(7)));
    let history = reply(
        &mut state,
        effect,
        Response::Command(Box::new(command("Review", 3))),
    );
    reply(&mut state, history, Response::History(runs));
    let names = names(&state);
    assert!(
        names.iter().any(|name| name == "Open agent, Issue #12"),
        "{names:?}"
    );
    assert!(matches!(
        state.update(Action::OpenRun(agent)),
        Some(Effect::OpenAgent(opened)) if opened == agent
    ));
}

fn under_way(run: RunSummary) -> RunSummary {
    RunSummary {
        state: crate::agent_execution::State::Accepted,
        ..run
    }
}

fn reads_history(effect: &Option<Effect>) -> bool {
    matches!(requested(effect), Some(Request::History { .. }))
}

fn shown_states(state: &State) -> Vec<&'static str> {
    let History::Read(runs) = &state.history else {
        panic!("the runs are listed");
    };
    runs.iter().map(run_state).collect()
}

#[test]
fn history_shows_when_an_accepted_run_waits_for_a_slot_or_busy_agent() {
    use crate::{agent_execution::concurrency::SlotOccupancy, commands::RunWait};

    let starting = under_way(run(None, None));
    let waiting_slot = RunSummary {
        waits: Some(RunWait::Slot),
        slots: Some(SlotOccupancy {
            running: 4,
            limit: 4,
            interrupted: 3,
            your_interrupted: 0,
        }),
        ..under_way(run(None, None))
    };
    let waiting_agent = RunSummary {
        waits: Some(RunWait::Agent),
        ..under_way(run(None, None))
    };
    let waiting_other = RunSummary {
        waits: Some(RunWait::Other),
        ..under_way(run(None, None))
    };
    let mut state = State::default();
    let effect = state.update(Action::Select(Uuid::from_u128(7)));
    let history = reply(
        &mut state,
        effect,
        Response::Command(Box::new(command("Review", 3))),
    );
    reply(
        &mut state,
        history,
        Response::History(vec![waiting_slot, waiting_agent, waiting_other, starting]),
    );
    assert_eq!(
        shown_states(&state),
        [
            "Waiting for an agent slot",
            "Starts when the agent's turn ends",
            "Not started yet",
            "Starting",
        ]
    );
}

/// An open page's runs go on without it being opened again, and are read only
/// when one it lists as under way may have.
#[test]
fn an_open_page_follows_its_runs_to_their_end() {
    let mut state = State::default();
    let started = under_way(run(None, None));
    let agent = started.agent;
    let effect = state.update(Action::Select(Uuid::from_u128(7)));
    let history = reply(
        &mut state,
        effect,
        Response::Command(Box::new(command("Review", 3))),
    );
    reply(
        &mut state,
        history,
        Response::History(vec![started.clone()]),
    );
    assert_eq!(shown_states(&state), ["Starting"]);
    assert!(state.agents_changed([AgentId::new()].into_iter()).is_none());

    let read = state.agents_changed([AgentId::new(), agent].into_iter());
    assert!(reads_history(&read));
    // It goes on once more while that is read, which may miss it.
    assert!(state.agents_changed([agent].into_iter()).is_none());
    let again = reply(&mut state, read, Response::History(vec![started.clone()]));
    assert!(reads_history(&again));
    assert_eq!(shown_states(&state), ["Starting"], "it stays until then");
    let ended = RunSummary {
        state: crate::agent_execution::State::Succeeded,
        ..started
    };
    assert!(reply(&mut state, again, Response::History(vec![ended])).is_none());
    assert_ne!(shown_states(&state), ["Starting"]);
    assert!(state.agents_changed([agent].into_iter()).is_none());
}

/// The list says when a command last ran, and is read again after the window
/// lost touch, when a run may have ended unheard.
#[test]
fn the_command_list_brings_an_open_page_its_new_runs() {
    let mut state = State::default();
    open(&mut state, command("Review", 3));
    let mut row = summary(&command("Review", 3));
    assert!(state.set_catalog(&[row.clone()], Catalog::Read).is_none());
    row.last_run_at = Some(1);
    let read = state.set_catalog(&[row.clone()], Catalog::Read);
    assert!(reads_history(&read));
    reply(
        &mut state,
        read,
        Response::History(vec![under_way(run(None, None))]),
    );
    let read = state.set_catalog(&[row.clone()], Catalog::Read);
    assert!(reads_history(&read), "it may have ended");
    // One that can't be read leaves what was.
    let Some(Effect::Request { sequence, .. }) = read else {
        unreachable!()
    };
    let failed = state.update(Action::Received {
        sequence,
        result: Arc::new(Err("Connection lost".into())),
    });
    assert!(failed.is_none(), "nor is it asked for over and over");
    assert_eq!(shown_states(&state), ["Starting"]);
    let read = state.set_catalog(&[row.clone()], Catalog::Read);
    reply(&mut state, read, Response::History(vec![run(None, None)]));
    assert!(state.set_catalog(&[row], Catalog::Read).is_none());
}

/// A removal takes the place of a read of the runs, and may be refused.
#[test]
fn a_refused_removal_still_reads_the_runs() {
    let mut state = State::default();
    let effect = state.update(Action::Select(Uuid::from_u128(7)));
    let history = reply(
        &mut state,
        effect,
        Response::Command(Box::new(command("Review", 3))),
    );
    assert!(reads_history(&history));
    state.update(Action::Remove);
    let removal = state.update(Action::ConfirmRemove);
    let read = reply(
        &mut state,
        removal,
        Response::Refused(crate::commands::RunError::CommandUnavailable {
            command: Uuid::from_u128(7),
        }),
    );
    assert!(reads_history(&read));
}

/// What a pane draws, and where.
#[derive(Default)]
struct Drawn {
    texts: Vec<(String, cosmic::iced::Rectangle)>,
    /// The viewport of each region that scrolls.
    scrolling: Vec<cosmic::iced::Rectangle>,
}

impl cosmic::iced::advanced::widget::Operation for Drawn {
    fn traverse(
        &mut self,
        visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        visit(self);
    }
    fn text(&mut self, _: Option<&widget::Id>, bounds: cosmic::iced::Rectangle, text: &str) {
        self.texts.push((text.to_owned(), bounds));
    }
    fn scrollable(
        &mut self,
        _: Option<&widget::Id>,
        bounds: cosmic::iced::Rectangle,
        _: cosmic::iced::Rectangle,
        _: cosmic::iced::Vector,
        _: &mut dyn cosmic::iced::advanced::widget::operation::Scrollable,
    ) {
        self.scrolling.push(bounds);
    }
}

impl Drawn {
    fn text(&self, label: &str) -> cosmic::iced::Rectangle {
        self.texts
            .iter()
            .find(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("{label:?} is drawn in {:?}", self.texts))
            .1
    }
}

/// The texts `state` draws in a pane `width` wide.
fn texts(state: &State, width: f32) -> Vec<String> {
    drawn(state, width, 700.0)
        .texts
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

fn drawn(state: &State, width: f32, height: f32) -> Drawn {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};

    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut element = state.view(Some(&[]));
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(width, height)),
    );
    let mut drawn = Drawn::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut drawn);
    drawn
}

/// A form scrolls under its heading, so why a save was refused stands above
/// the form, whole, however long the form is.
#[test]
fn a_refused_save_says_why_above_the_form_that_scrolls() {
    let mut state = State::default();
    state.update(Action::New);
    assert!(state.update(Action::Save).is_none());
    let why = state.error.clone().expect("a command needs a name");
    for width in [400.0, 1200.0] {
        let drawn = drawn(&state, width, 400.0);
        let told: Vec<_> = drawn
            .texts
            .iter()
            .filter(|(text, _)| *text == why)
            .map(|(_, bounds)| *bounds)
            .collect();
        let [told] = told[..] else {
            panic!("{width}: told once in {:?}", drawn.texts);
        };
        let field = drawn.text("Runs on");
        let form = drawn
            .scrolling
            .iter()
            .filter(|region| region.y <= field.y)
            .max_by(|one, other| one.y.total_cmp(&other.y))
            .expect("the form scrolls");
        assert!(told.y + told.height <= form.y, "{width}: {told:?} {form:?}");
        assert!(form.y + form.height <= 400.0, "{width}: {form:?}");
    }
}

/// With no command open, a narrow pane shows its list alone, which has to say
/// why the one asked for isn't there.
#[test]
fn a_refused_read_is_told_above_the_list_of_a_narrow_pane() {
    let mut state = State::default();
    let effect = state.update(Action::Select(Uuid::from_u128(7)));
    reply(
        &mut state,
        effect,
        Response::Refused(crate::commands::RunError::CommandUnavailable {
            command: Uuid::from_u128(7),
        }),
    );
    for width in [400.0, 800.0] {
        let texts = texts(&state, width);
        assert!(
            texts.iter().any(|text| text.contains("was removed")),
            "{width}: {texts:?}"
        );
        assert_eq!(
            texts
                .iter()
                .filter(|text| *text == "Loading commands…")
                .count(),
            1,
            "the list is drawn once at {width}: {texts:?}"
        );
    }
}

/// Nobody has to learn a placeholder to write a command.
#[test]
fn the_instructions_hint_says_what_the_agent_is_given() {
    let mut draft = Draft::new(None, &BTreeSet::new());
    assert_eq!(
        draft.placeholders(),
        "To say where it runs, write {{repo}} or {{project}}."
    );
    draft.asks = true;
    assert_eq!(
        draft.placeholders(),
        "What you type at run time is added at the end. You can also write {{repo}}, {{project}} and {{input}} where you want them."
    );
    draft.accepts = 1;
    assert_eq!(
        draft.placeholders(),
        "The pull request's link, title, description and branch are added for the agent, and so is what you type at run time. You can also write {{pr.url}}, {{pr.number}}, {{repo}}, {{project}} and {{input}} where you want them."
    );
}

/// What the window saved comes back in the form it was written in, once, and
/// goes when it is saved or discarded.
#[test]
fn what_was_written_in_a_form_comes_back_with_it() {
    let reopened = |written: &State| {
        let saved = serde_json::to_string(&written.unsent()).unwrap();
        let mut state = State::default();
        state.restore_unsent(serde_json::from_str(&saved).unwrap());
        assert_eq!(
            state.unsent(),
            written.unsent(),
            "kept until its form opens"
        );
        state
    };
    let mut state = State::default();
    state.start_new();
    assert!(state.unsent().is_empty(), "nothing is written yet");
    type_name(&mut state, "Triage");
    state.update(Action::Prompt(text_editor::Action::Edit(
        text_editor::Edit::Paste(Arc::new("Sort the new issues".into())),
    )));
    state.update(Action::AddVariant);
    state.update(Action::VariantModelId(1, "some-model".into()));
    let written = state.draft.as_ref().unwrap().values();
    // A save whose reply is lost is sent again as the same request.
    let first = sent(state.update(Action::Save));

    let mut state = reopened(&state);
    open(&mut state, command("Review PR", 3));
    state.update(Action::Edit);
    assert_eq!(state.draft.as_ref().unwrap().name, "Review PR");
    state.update(Action::CancelEdit);
    state.start_new();
    assert_eq!(state.draft.as_ref().unwrap().values(), written);
    assert_eq!(state.unsent().len(), 1);
    assert_eq!(sent(state.update(Action::Save)), first);

    // An edit comes back against the revision it was written on.
    let mut state = State::default();
    open(&mut state, command("Review PR", 3));
    state.update(Action::Edit);
    type_name(&mut state, "Review");
    let mut state = reopened(&state);
    open(&mut state, command("Review PR", 4));
    state.update(Action::Edit);
    assert!(matches!(
        sent(state.update(Action::Save)),
        Request::Edit { revision: 3, definition, .. } if definition.name == "Review"
    ));

    // The palette's Edit opens the same form.
    let mut state = State::default();
    let saved = command("Review PR", 3);
    let id = saved.id;
    open(&mut state, saved.clone());
    state.update(Action::Edit);
    type_name(&mut state, "Review");
    let mut state = reopened(&state);
    let effect = state.edit_saved(id);
    reply(&mut state, effect, Response::Command(Box::new(saved)));
    assert_eq!(state.draft.as_ref().unwrap().name, "Review");

    // Discarded, or its command gone, it is kept no longer.
    let mut state = State::default();
    state.start_new();
    type_name(&mut state, "Discarded");
    state.update(Action::CancelEdit);
    state.update(Action::DiscardDraft);
    assert!(state.unsent().is_empty());
    open(&mut state, command("Review PR", 3));
    state.update(Action::Edit);
    type_name(&mut state, "Review");
    let mut state = reopened(&state);
    state.set_catalog(&[], Catalog::Read);
    assert!(state.unsent().is_empty());
}

#[test]
fn the_form_that_was_open_opens_again_with_what_was_written() {
    let next_window = |written: &State| {
        let shown = serde_json::to_string(&written.shown()).unwrap();
        let mut state = State::default();
        state.restore_unsent(written.unsent());
        state.show_again(serde_json::from_str(&shown).unwrap());
        state
    };
    let mut state = State::default();
    open(&mut state, command("Review PR", 3));
    state.update(Action::Edit);
    type_name(&mut state, "Review it");
    // Ended once more before the daemon answered it.
    let mut state = next_window(&next_window(&state));
    let (step, left) = state.take_step().unwrap();
    let read = state.update(step);
    state.return_to(left);
    assert!(state.take_step().is_none(), "it is being read");
    let history = reply(
        &mut state,
        read,
        Response::Command(Box::new(command("Review PR", 3))),
    );
    reply(&mut state, history, Response::History(Vec::new()));
    let (step, left) = state.take_step().unwrap();
    state.update(step);
    state.return_to(left);
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.name, "Review it");
    assert_eq!(draft.base, Some((command("", 3).id, 3)));
    assert!(state.take_step().is_none());

    let mut state = State::default();
    state.start_new();
    type_name(&mut state, "Triage");
    let mut state = next_window(&state);
    let (step, _) = state.take_step().unwrap();
    state.update(step);
    assert_eq!(state.draft.as_ref().unwrap().name, "Triage");
}

#[test]
fn cancelling_a_command_draft_returns_focus_to_the_control_that_opened_it() {
    fn focused(effect: Option<Effect>) -> Option<widget::Id> {
        match effect {
            Some(Effect::Focus(id) | Effect::Return { focus: id, .. }) => Some(id),
            _ => None,
        }
    }

    // Cancelling a new command with nothing open behind it returns to New command.
    let mut state = State::default();
    state.start_new();
    assert_eq!(focused(state.update(Action::CancelEdit)), Some(new_id()));

    // Cancelling an edit of an open saved command returns to its Edit button.
    let mut state = State::default();
    open(&mut state, command("Review PR", 3));
    assert_eq!(focused(state.update(Action::Edit)), Some(name_id()));
    assert_eq!(focused(state.update(Action::CancelEdit)), Some(edit_id()));

    // Discarding a dirty edit through the confirmation prompt also returns to Edit.
    assert_eq!(focused(state.update(Action::Edit)), Some(name_id()));
    type_name(&mut state, "Changed");
    assert_eq!(
        focused(state.update(Action::CancelEdit)),
        Some(keep_editing_id())
    );
    assert_eq!(focused(state.update(Action::DiscardDraft)), Some(edit_id()));

    // A saved command's page has no New command, so cancelling one started
    // over it, as the palette can, returns to the page's first control.
    assert_eq!(focused(state.update(Action::New)), Some(name_id()));
    assert_eq!(focused(state.update(Action::CancelEdit)), Some(back_id()));

    // Cancelling a duplicate returns focus to Duplicate.
    assert_eq!(focused(state.update(Action::Duplicate)), Some(name_id()));
    assert_eq!(
        focused(state.update(Action::CancelEdit)),
        Some(duplicate_id())
    );
}

/// A command opens in the list's place, so going back finds the list as it
/// was left, on the command's row, once a changed draft was asked about.
#[test]
fn going_back_returns_to_the_command_s_row_where_the_list_was_left() {
    let mut state = State::default();
    let saved = command("Review PR", 3);
    let id = saved.id;
    state.update(Action::Scrolled(240.0));
    open(&mut state, saved);
    for changed in [false, true] {
        if changed {
            open(&mut state, command("Review PR", 3));
            state.update(Action::Edit);
            type_name(&mut state, "Changed");
        }
        let mut left = state.update(Action::Browse);
        if changed {
            assert!(matches!(left, Some(Effect::Focus(id)) if id == keep_editing_id()));
            left = state.update(Action::DiscardDraft);
        }
        assert!(
            matches!(
                left,
                Some(Effect::Return { ref focus, offset }) if *focus == row_id(id) && offset == 240.0
            ),
            "{changed}"
        );
        assert!(!state.is_open());
    }
}

/// The list and an open command take each other's place at every width, and
/// an open command has one way back.
#[test]
fn an_open_command_takes_the_list_s_place() {
    let mut state = State::default();
    let saved = command("Review PR", 3);
    let summary = Summary {
        description: "Lists what could break".into(),
        accepts: Accepts::PullRequest,
        ..summary(&saved)
    };
    state.set_catalog(std::slice::from_ref(&summary), Catalog::Read);
    for width in [400.0, 1_200.0] {
        let texts = texts(&state, width);
        assert!(
            texts.contains(&"Lists what could break".into()),
            "{texts:?}"
        );
        assert_eq!(
            texts.contains(&"Pull request".into()),
            width >= TARGET_MIN_WIDTH,
            "{texts:?}"
        );
    }
    open(&mut state, saved);
    for width in [400.0, 1_200.0] {
        let texts = texts(&state, width);
        assert!(texts.contains(&"Review PR".into()), "{texts:?}");
        assert!(!texts.contains(&"Commands".into()), "{texts:?}");
    }
    let names = names(&state);
    assert_eq!(
        names
            .iter()
            .filter(|name| *name == "Back to commands")
            .count(),
        1,
        "{names:?}"
    );
    assert!(
        names.iter().any(|name| name == "Duplicate"),
        "open command header must include Duplicate: {names:?}"
    );
}

#[test]
fn command_detail_shows_human_model_and_effort_labels() {
    let mut state = State::default();
    state.set_models(Models {
        latest: BTreeMap::from([(
            Provider::Codex,
            vec![crate::chat::Model {
                id: "gpt-6-luna".into(),
                label: "GPT-6 Luna".into(),
                reasoning: vec!["xhigh".into()],
            }],
        )]),
        accounts: BTreeMap::new(),
    });
    let mut saved = command("Audit", 1);
    saved.definition.variants = vec![Variant {
        provider: Provider::Codex,
        model: Some("gpt-6-luna".into()),
        reasoning_effort: Some("xhigh".into()),
        permission_mode: None,
    }];
    open(&mut state, saved);
    let shown = texts(&state, 900.0);
    assert!(
        shown
            .iter()
            .any(|text| text == "Codex · GPT-6 Luna · Extra high effort"),
        "{shown:?}"
    );
    assert!(
        !shown
            .iter()
            .any(|text| text.contains("gpt-6-luna") || text.contains("xhigh")),
        "{shown:?}"
    );
}

#[test]
fn command_editor_puts_cancel_and_save_in_sticky_header() {
    let mut state = State::default();
    state.start_new();
    let header_names = crate::ui_controls::accessibility_probe::assert_controls_whole_at(
        |width| state.header(width),
        1200.0,
        &[900.0, 420.0, 320.0],
    );
    assert!(
        header_names.iter().any(|name| name == "Cancel"),
        "{header_names:?}"
    );
    assert!(
        header_names.iter().any(|name| name == "Save command"),
        "{header_names:?}"
    );
    assert!(
        !header_names.iter().any(|name| name == "New command"),
        "editing header replaces New command: {header_names:?}"
    );
    // Cancel and Save command appear once as controls in the whole pane (in the header, not duplicated in the footer).
    let pane_controls: Vec<String> =
        crate::ui_controls::accessibility_probe::control_bounds(state.view(Some(&[])), 900.0)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
    assert_eq!(
        pane_controls
            .iter()
            .filter(|name| *name == "Cancel")
            .count(),
        1,
        "{pane_controls:?}"
    );
    assert_eq!(
        pane_controls
            .iter()
            .filter(|name| *name == "Save command")
            .count(),
        1,
        "{pane_controls:?}"
    );
}

#[test]
fn duplicating_a_command_creates_a_clean_copy_draft_without_taking_unsent_new_draft() {
    let mut state = State::default();
    // An unrelated unsent new draft must not overwrite a duplicated command.
    state.start_new();
    type_name(&mut state, "Unrelated");
    let saved_unsent = state.unsent();
    let mut state = State::default();
    state.restore_unsent(saved_unsent);

    let first = command("Review", 2);
    let mut second = command("Review copy", 1);
    second.id = Uuid::from_u128(8);
    state.set_catalog(&[summary(&first), summary(&second)], Catalog::Read);
    open(&mut state, first.clone());

    assert!(matches!(state.update(Action::Duplicate), Some(Effect::Focus(id)) if id == name_id()));
    let draft = state.draft.as_ref().unwrap();
    assert_eq!(draft.base, None);
    assert_eq!(draft.name, "Review copy 2");
    assert!(!state.has_draft(), "an untouched duplicate is not dirty");

    let Request::Create { definition, .. } = sent(state.update(Action::Save)) else {
        panic!("saving a duplicate creates a new command");
    };
    assert_eq!(definition.name, "Review copy 2");
    assert_eq!(definition.prompt, first.definition.prompt);
    assert_eq!(definition.accepts, first.definition.accepts);
}

#[test]
fn failed_command_history_offers_try_again_that_reloads_history() {
    let mut state = State::default();
    let saved = command("Review", 1);
    let effect = state.update(Action::Select(saved.id));
    let history = reply(&mut state, effect, Response::Command(Box::new(saved)));
    let Some(Effect::Request { sequence, .. }) = history else {
        panic!("expected history request");
    };
    state.update(Action::Received {
        sequence,
        result: Arc::new(Err("Connection lost".into())),
    });
    assert!(matches!(state.history, History::Failed(_)));
    let pane_names = names(&state);
    assert!(
        pane_names.iter().any(|name| name == "Try again"),
        "{pane_names:?}"
    );
    let retry = state.update(Action::ReloadHistory);
    assert!(reads_history(&retry), "Try again must re-request history");
    assert!(matches!(state.history, History::Unread));
}

#[test]
fn empty_commands_page_explains_commands_briefly() {
    let mut state = State::default();
    state.set_catalog(&[], Catalog::Read);
    let shown = texts(&state, 900.0);
    assert!(
        shown.iter().any(|text| text == "No commands yet"),
        "{shown:?}"
    );
    assert!(
        shown
            .iter()
            .any(|text| text
                == "Save instructions you give agents often and run them from the palette."),
        "{shown:?}"
    );
}
