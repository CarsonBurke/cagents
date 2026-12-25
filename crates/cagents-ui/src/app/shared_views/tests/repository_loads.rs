//! Background repository loads share one scoped reconciliation; see
//! [`Cagents::defer_repository_reconciliation`].

use super::*;
use crate::app::projection_oracle::assert_projected;
use crate::app::terminal_output_tests::projections;
use crate::model::WorktreeId;
use crate::workspace_model::{ModelChannel, ModelProject};

/// One restored project: its registry rows and the panes the registry holds
/// for it that this window has not adopted yet.
struct RestoredProject {
    id: ProjectId,
    repository_id: RepositoryId,
    worktree: WorktreeId,
    channel: ChannelId,
    channel_pane: (CardId, BrowserId),
    worktree_pane: (CardId, BrowserId),
}

/// A window whose registry already holds three projects, each with a channel
/// and a worktree view this window has never adopted, plus a channel of its
/// own the registry has never heard of. A fourth project, with a channel of its
/// own, is one the registry has never heard of either. An unrelated project is
/// already settled. Identifiers are fixed, so every [`Self::app`] is the same
/// window.
struct RestoredWorkspace {
    id: crate::model::WorkspaceId,
    identity: uuid::Uuid,
    unrelated: (ProjectId, RepositoryId, ChannelId, CardId, BrowserId),
    unshared: ChannelId,
    projects: Vec<RestoredProject>,
    /// The project the registry lacks, and its channel.
    unknown: (ProjectId, RepositoryId, ChannelId),
}

fn browser_pane((id, browser): (CardId, BrowserId), title: &str) -> Pane {
    Pane {
        id,
        title: title.into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Browser(BrowserSession {
            id: browser,
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
    }
}

fn repository(index: usize) -> PathBuf {
    PathBuf::from(format!("/repositories/project-{index}/.git"))
}

fn root(index: usize) -> PathBuf {
    PathBuf::from(format!("/repositories/project-{index}"))
}

impl RestoredWorkspace {
    fn new() -> Self {
        Self {
            id: crate::model::WorkspaceId::new(),
            identity: uuid::Uuid::new_v4(),
            unrelated: (
                ProjectId::new(),
                RepositoryId::new(),
                ChannelId::new(),
                CardId::new(),
                BrowserId::new(),
            ),
            unshared: ChannelId::new(),
            projects: (0..3)
                .map(|_| RestoredProject {
                    id: ProjectId::new(),
                    repository_id: RepositoryId::new(),
                    worktree: WorktreeId::new(),
                    channel: ChannelId::new(),
                    channel_pane: (CardId::new(), BrowserId::new()),
                    worktree_pane: (CardId::new(), BrowserId::new()),
                })
                .collect(),
            unknown: (ProjectId::new(), RepositoryId::new(), ChannelId::new()),
        }
    }

    /// The window just before the loads land, and the loads, in order.
    fn app(&self) -> (Cagents, Vec<Message>) {
        let mut app = super::super::super::tests::context_inspector_test_app(false);
        let (unrelated, unrelated_id, unrelated_channel, card, browser) = self.unrelated;
        let unrelated_repository = PathBuf::from("/unrelated/.git");
        app.sidebar_model.projects.push(SidebarProject::new(
            unrelated,
            unrelated_id,
            "unrelated".into(),
            unrelated_repository.clone(),
            vec![],
            vec![],
        ));
        let durable = Arc::make_mut(&mut app.durable);
        durable.id = self.id;
        durable.workspace_model_identity = Some(self.identity);
        app.workspace_model.identity = self.identity;
        app.workspace_model.sequence = 1;
        app.workspace_model.projects.push(ModelProject {
            repository: unrelated_repository.clone(),
            name: "unrelated".into(),
            kind: Default::default(),
            ordinal: 0,
        });
        app.workspace_model.channels.push(ModelChannel {
            id: unrelated_channel,
            repository: unrelated_repository,
            title: "Unrelated".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        });
        let mut view = View::empty(unrelated_channel);
        view.revision = 1;
        view.panes.push(browser_pane((card, browser), "Unrelated"));
        app.workspace_model.views.push(view);
        app.shared_views
            .initialized
            .insert(Scope::Channel(unrelated_channel));
        drop(app.reconcile_workspace_model());
        assert!(
            app.durable.cards.iter().any(|state| state.id == card),
            "the unrelated project settles before the loads"
        );

        for (index, project) in self.projects.iter().enumerate() {
            let repository = repository(index);
            app.sidebar_model.projects.push(SidebarProject::new(
                project.id,
                project.repository_id,
                format!("project-{index}"),
                repository.clone(),
                vec![crate::sidebar::SidebarWorktree::from_durable(
                    project.worktree,
                    root(index),
                    Some("main".into()),
                )],
                vec![],
            ));
            app.repository_load.generations.insert(project.id, 1);
            app.workspace_model.projects.push(ModelProject {
                repository: repository.clone(),
                name: format!("project-{index}"),
                kind: Default::default(),
                ordinal: index as u32 + 1,
            });
            app.workspace_model.channels.push(ModelChannel {
                id: project.channel,
                repository: repository.clone(),
                title: format!("Channel {index}"),
                title_source: Default::default(),
                ordinal: index as u32 + 2,
                checkout: None,
                internal: false,
                agent_title: None,
            });
            let mut channel = View::empty(project.channel);
            channel.revision = 3;
            channel
                .panes
                .push(browser_pane(project.channel_pane, "Channel pane"));
            let worktree_scope = Scope::Worktree {
                repository,
                path: root(index),
            };
            // Scopes this window seeded on an earlier run: the registry's views
            // of them are what it adopts.
            app.shared_views
                .initialized
                .extend([Scope::Channel(project.channel), worktree_scope.clone()]);
            let mut worktree = View::empty(worktree_scope);
            worktree.revision = 2;
            worktree
                .panes
                .push(browser_pane(project.worktree_pane, "Worktree pane"));
            app.workspace_model.views.extend([channel, worktree]);
        }
        let (unknown, unknown_id, unknown_channel) = self.unknown;
        let unknown_index = self.projects.len();
        app.sidebar_model.projects.push(SidebarProject::new(
            unknown,
            unknown_id,
            format!("project-{unknown_index}"),
            repository(unknown_index),
            vec![],
            vec![],
        ));
        app.repository_load.generations.insert(unknown, 1);
        let durable = Arc::make_mut(&mut app.durable);
        for (id, project_id, ordinal) in [
            (self.unshared, self.projects[0].id, 9),
            (unknown_channel, unknown, 10),
        ] {
            durable.channels.push(ProjectChannel {
                id,
                project_id,
                title: "Never shared".into(),
                title_source: Default::default(),
                ordinal,
                shared: false,
                cards: vec![],
                focused: None,
                checkout: None,
            });
        }
        app.workspace_model.sequence = 2;

        let loads = self
            .projects
            .iter()
            .map(|project| project.id)
            .chain([unknown])
            .enumerate()
            .map(|(index, id)| Message::RepositoryLoaded {
                open_cards: false,
                project_id: id,
                generation: 1,
                result: Ok(Box::new(LoadedRepository {
                    name_from_checkout: true,
                    project: ProjectState {
                        kind: Default::default(),
                        id,
                        generation: 0,
                        name: format!("project-{index}"),
                        repository: repository(index),
                        existence: Existence::Open,
                    },
                    repository: None,
                    primary: None,
                    missing_checkout: None,
                    worktrees: vec![],
                    canonical_paths: HashMap::new(),
                    github: GitHubAvailability::NotAssociated,
                    review_binding: None,
                    head_repositories: HashMap::new(),
                })),
            })
            .collect();
        (app, loads)
    }
}

/// What a reconciliation leaves that later behaviour reads: the saved
/// workspace (whose save counter depends on how many passes saved it), the
/// registry model, what the window last projected for each scope, and what it
/// told the registry.
#[derive(Debug)]
struct Reconciled {
    durable: WorkspaceState,
    model: crate::workspace_model::WorkspaceModel,
    baseline: Vec<(Scope, Vec<Pane>)>,
    published: Vec<ModelEdit>,
}

fn reconciled(app: &Cagents, published: &TestModelRequests) -> Reconciled {
    assert!(app.pending_repository_reconciliation.is_empty());
    let mut durable = (*app.durable).clone();
    durable.generation = 0;
    let mut baseline = app
        .shared_views
        .baseline
        .iter()
        .map(|(scope, panes)| (scope.clone(), panes.clone()))
        .collect::<Vec<_>>();
    baseline.sort_by_key(|(scope, _)| format!("{scope:?}"));
    Reconciled {
        durable,
        model: app.workspace_model.clone(),
        baseline,
        published: std::iter::from_fn(|| published.try_recv().ok()).collect(),
    }
}

/// Startup's background loads now share one pass over their repositories'
/// scopes. That pass must leave exactly what a complete reconciliation of the
/// same loads leaves: the same adopted channels and panes, the same saved
/// workspace, the same edits sent to the registry. It must also leave the
/// same state as a pass after each load, which is how loads reconciled before
/// they were coalesced (here run with the rest of the current code, not
/// against the older revision).
#[test]
fn coalesced_repository_loads_leave_what_a_complete_reconciliation_leaves() {
    let workspace = RestoredWorkspace::new();
    let run = |deliver: &dyn Fn(&mut Cagents, Vec<Message>)| {
        let (mut app, loads) = workspace.app();
        let (sender, published) = test_model_channel();
        app.workspace_model_tx = sender;
        deliver(&mut app, loads);
        reconciled(&app, &published)
    };

    let coalesced = run(&|app, loads| {
        for load in loads {
            drop(app.update(load));
        }
        assert_eq!(app.pending_repository_reconciliation.len(), 4);
        drop(app.update(Message::RepositoryReconciliationDue));
    });
    let per_load = run(&|app, loads| {
        for load in loads {
            drop(app.update(load));
            drop(app.update(Message::RepositoryReconciliationDue));
        }
    });
    let complete = run(&|app, loads| {
        for load in loads {
            drop(app.update(load));
        }
        drop(app.reconcile_workspace_model());
    });

    // The comparison means something only if the loads had work to do.
    for (index, project) in workspace.projects.iter().enumerate() {
        let channel = coalesced
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == project.channel)
            .unwrap_or_else(|| panic!("project {index}'s registry channel is adopted"));
        assert_eq!(channel.cards, [project.channel_pane.0]);
        assert!(
            coalesced
                .durable
                .cards
                .iter()
                .any(|card| card.id == project.worktree_pane.0),
            "project {index}'s worktree pane is adopted"
        );
    }
    assert!(
        coalesced.published.iter().any(
            |edit| matches!(edit, ModelEdit::CreateChannel { id, .. } if *id == workspace.unshared)
        ),
        "the channel the registry never heard of is introduced"
    );
    let (_, _, unknown_channel) = workspace.unknown;
    let unknown = repository(workspace.projects.len());
    let opened = coalesced
        .published
        .iter()
        .position(|edit| matches!(edit, ModelEdit::OpenProject { repository, .. } if *repository == unknown))
        .expect("the project the registry lacks is opened");
    let created = coalesced
        .published
        .iter()
        .position(
            |edit| matches!(edit, ModelEdit::CreateChannel { id, .. } if *id == unknown_channel),
        )
        .expect("its channel is introduced");
    assert!(opened < created, "a channel's project is opened before it");
    // The load opens the project; until its receipt arrives the registry's
    // model still lacks it, so the pass that republishes its channel opens
    // it once more. `OpenProject` is an upsert, so the second commits nothing.
    assert_eq!(
        coalesced
            .published
            .iter()
            .filter(|edit| matches!(edit, ModelEdit::OpenProject { repository, .. } if *repository == unknown))
            .count(),
        2,
        "once by the load, once ahead of its channel in the shared pass"
    );
    assert!(
        !coalesced.published.iter().any(|edit| matches!(edit,
            ModelEdit::OpenProject { repository, .. } if *repository != unknown)),
        "projects the registry holds are not opened again"
    );

    for (name, other) in [("complete", &complete), ("per load", &per_load)] {
        assert_eq!(
            coalesced.durable, other.durable,
            "saved workspace vs {name}"
        );
        assert_eq!(coalesced.model, other.model, "registry model vs {name}");
        assert_eq!(
            coalesced.baseline, other.baseline,
            "projected views vs {name}"
        );
    }
    assert_eq!(coalesced.published, complete.published);
    // A pass per load sends the same edits, but each pass re-sends what the
    // registry has not acknowledged yet, and the first pass runs before the
    // later loads open their projects: the same edits, in another order.
    let distinct = |edits: &[ModelEdit]| {
        let mut distinct = Vec::new();
        for edit in edits {
            if !distinct.contains(edit) {
                distinct.push(edit.clone());
            }
        }
        distinct.sort_by_key(|edit| format!("{edit:?}"));
        distinct
    };
    assert_eq!(
        distinct(&coalesced.published),
        distinct(&per_load.published)
    );
}

/// Opening a project's cards is the user waiting on that project, so its load
/// reconciles at once rather than joining a run of background loads.
#[test]
fn a_load_that_opens_cards_reconciles_at_once() {
    let workspace = RestoredWorkspace::new();
    let (mut app, mut loads) = workspace.app();
    let Message::RepositoryLoaded {
        open_cards,
        project_id,
        ..
    } = &mut loads[0]
    else {
        unreachable!()
    };
    *open_cards = true;
    let project = *project_id;

    drop(app.update(loads.remove(0)));

    assert!(app.pending_repository_reconciliation.is_empty());
    let channel = workspace.projects[0].channel;
    assert!(
        app.durable.channels.iter().any(|local| local.id == channel),
        "the opened project's registry channel is adopted by the load itself"
    );
    assert_eq!(app.sidebar_model.project(project).unwrap().id, project);
}

/// A run of background loads projects once before the pass that reconciles
/// them, however many there are. It leaves the workspace that projecting after
/// each load leaves, with everything the window derives from it current.
#[test]
fn background_loads_share_one_projection() {
    let workspace = RestoredWorkspace::new();
    let run = |shares: bool| {
        let (mut app, loads) = workspace.app();
        let (sender, published) = test_model_channel();
        app.workspace_model_tx = sender;
        drop(app.project_workspace(false));
        if shares {
            app.shared_projection.enable();
        }
        let before = projections();
        for load in loads {
            drop(app.update(load));
        }
        let loading = projections() - before;
        drop(app.update(Message::RepositoryReconciliationDue));
        let reconciled = projections() - before;
        // The run's own message finds nothing left owed.
        drop(app.update(Message::SharedProjectionDue));
        assert_eq!(projections() - before, reconciled);
        assert_projected(&mut app);
        ((loading, reconciled), self::reconciled(&app, &published))
    };

    let (passes, shared) = run(true);
    assert_eq!(passes, (0, 2));
    let (passes, each) = run(false);
    assert_eq!(passes, (4, 5));
    assert_eq!(shared.durable, each.durable);
    assert_eq!(shared.model, each.model);
    assert_eq!(shared.baseline, each.baseline);
}

/// A message that is no part of the run finds what the loads left owed both
/// projected and reconciled, in that order.
#[test]
fn another_message_settles_the_loads_before_it() {
    let (mut app, loads) = RestoredWorkspace::new().app();
    drop(app.project_workspace(false));
    app.shared_projection.enable();
    let before = projections();
    for load in loads {
        drop(app.update(load));
    }
    assert!(!app.pending_repository_reconciliation.is_empty());
    assert_eq!(projections() - before, 0);
    // Owes nothing itself: the loads' projection and the reconciliation's.
    drop(app.update(Message::NavigationSaveDue(u64::MAX)));
    assert!(app.pending_repository_reconciliation.is_empty());
    assert_eq!(projections() - before, 2);
    assert_projected(&mut app);
}

/// Repaint ticks leave a run's projection owed; the run's own message, or any
/// message that is no part of the run, runs it once.
#[test]
fn a_run_projects_once_it_ends() {
    let arrival = || {
        Message::GitUi(git_ui::Action::Remote {
            project: ProjectId::new(),
            generation: 1,
            result: Err("answered after the project closed".into()),
        })
    };
    let mut app = super::super::super::tests::context_inspector_test_app(false);
    drop(app.project_workspace(false));
    app.shared_projection.enable();

    let before = projections();
    for _ in 0..3 {
        drop(app.update(arrival()));
        drop(app.update(Message::ChatUi(chat_ui::Action::Tick)));
    }
    assert_eq!(projections() - before, 0);
    drop(app.update(Message::SharedProjectionDue));
    assert_eq!(projections() - before, 1);

    drop(app.update(arrival()));
    assert_eq!(projections() - before, 1);
    // Owes nothing itself: what runs is what the arrival left.
    drop(app.update(Message::NavigationSaveDue(u64::MAX)));
    assert_eq!(projections() - before, 2);
}
