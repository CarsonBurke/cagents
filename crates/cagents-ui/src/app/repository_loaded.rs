//! Applying a project's loaded repository, worktrees and GitHub state to the
//! sidebar, the open cards and the refresh bookkeeping.
use super::*;
use crate::project_location::ProjectLocation;
use std::ops::ControlFlow;

/// The selected checkout and the exact identity it was resolved against.
#[derive(Debug, Clone)]
pub struct PickedRepository {
    pub(super) checkout: PathBuf,
    pub(super) repository: PathBuf,
    pub(super) kind: ProjectKind,
}

/// An explicit Open may create a channel. Keep its loaded result until the
/// same registry is writable, then run the normal load-generation checks.
#[derive(Debug)]
pub(super) struct HeldOpen {
    registry: uuid::Uuid,
    generation: u64,
    loaded: Box<LoadedRepository>,
}

impl Cagents {
    pub(super) fn resume_workspace_project_writes(&mut self) -> Task<Message> {
        if self.workspace_write_held() {
            return Task::none();
        }
        let registry = self.workspace_model.identity;
        let mut opens = std::mem::take(&mut self.project_ui.held_repository_opens)
            .into_iter()
            .collect::<Vec<_>>();
        opens.sort_unstable_by_key(|(_, held)| held.generation);
        let mut tasks = Vec::with_capacity(opens.len() + 2);
        for (project_id, held) in opens {
            let HeldOpen {
                registry: expected,
                generation,
                loaded,
            } = held;
            let result = if expected == registry {
                Ok(loaded)
            } else {
                Err("Your projects changed meanwhile. Open the project again.".into())
            };
            tasks.push(self.dispatch(Message::RepositoryLoaded {
                open_cards: true,
                project_id,
                generation,
                result,
            }));
        }
        for (project, (expected, repository)) in
            std::mem::take(&mut self.project_ui.held_repository_publications)
        {
            if expected == registry
                && self
                    .sidebar_model
                    .project(project)
                    .is_some_and(|current| current.repository == repository)
            {
                self.publish_project_opened(project);
            }
        }
        tasks.push(self.resume_device_workspace_open());
        tasks.push(self.resume_workspace_worktree_deletions());
        Task::batch(tasks)
    }

    pub(super) fn publish_loaded_workspace_project(&mut self, project: ProjectId) {
        if !self.workspace_write_held() {
            self.project_ui
                .held_repository_publications
                .remove(&project);
            self.publish_project_opened(project);
        } else if let Some(row) = self.sidebar_model.project(project) {
            self.project_ui.held_repository_publications.insert(
                project,
                (self.workspace_model.identity, row.repository.clone()),
            );
        }
    }

    pub(super) fn resolve_picked_repository(
        &mut self,
        path: PathBuf,
        project_id: ProjectId,
        kind: Option<ProjectKind>,
    ) -> Task<Message> {
        if self.project_ui.resolving_picks.contains_key(&project_id) {
            return Task::none();
        }
        let closed = self.project_close_observations();
        self.project_ui.resolving_picks.insert(project_id, closed);
        let known = self.known_projects();
        let closed_keys = self
            .project_ui
            .closed
            .iter()
            .chain(&self.workspace_model.closed_projects)
            .cloned()
            .collect::<HashSet<_>>();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let checkout = path.canonicalize().map_err(|error| {
                    let cause = format!("could not resolve project {}: {error}", path.display());
                    let summary = project_path_error(&path, kind, error);
                    repository_load::RepositoryLoadError::with_cause(summary, cause)
                })?;
                let open = |path: &Path| repository_load::known_kind(&known, path);
                let known = open(&checkout).or(kind.filter(|kind| *kind == ProjectKind::Folder));
                let reopened = || {
                    ProjectLocation::reopened(checkout.clone(), &open, &|path| {
                        closed_keys.contains(path)
                    })
                };
                let location = if let Some(known) = known {
                    ProjectLocation::recorded(checkout.clone(), known, &open)
                } else if let Some(location) = reopened() {
                    location
                } else {
                    let location = crate::project_location::discover_checkout(&checkout)
                        .map_err(|error| {
                            repository_load::discover_checkout_error(&checkout, error)
                        })?
                        .among(&open);
                    if kind == Some(ProjectKind::Git) && location.kind != ProjectKind::Git {
                        return Err(repository_load::RepositoryLoadError::plain(format!(
                            "{} is no longer a Git checkout",
                            display_path(&checkout)
                        )));
                    }
                    if location.kind == ProjectKind::Git {
                        crate::project_location::remember_opened_checkout(&checkout, &location.key);
                    }
                    location
                };
                Ok(PickedRepository {
                    checkout,
                    repository: location.key,
                    kind: location.kind,
                })
            })
            .await
            .map_err(|error| {
                repository_load::RepositoryLoadError::with_cause(
                    "The project reader stopped unexpectedly",
                    format!("project picker discovery join failed: {error}"),
                )
            })
            .and_then(|result| result);
            Message::RepositoryLocationResolved { project_id, result }
        })
    }

    pub(super) fn picked_repository_resolved(
        &mut self,
        project_id: ProjectId,
        result: Result<PickedRepository, repository_load::RepositoryLoadError>,
    ) -> Task<Message> {
        let Some(closed_at_selection) = self.project_ui.resolving_picks.remove(&project_id) else {
            return Task::none();
        };
        let PickedRepository {
            checkout,
            repository,
            kind,
        } = match result {
            Ok(resolved) => resolved,
            Err(error) => {
                self.status = Some(match &error.cause {
                    Some(cause) => TransientNotice::failure(
                        Raised::Asked,
                        error.summary.clone(),
                        cause.clone(),
                    ),
                    None => TransientNotice::error(Raised::Asked, error.summary.clone()),
                });
                finish_repository_load_failure(&mut self.sidebar_model, project_id, error);
                return Task::none();
            }
        };
        if self.project_ui.is_reopening(&repository) {
            self.report_wait(
                Wait::ProjectOpening(repository),
                TransientNotice::warning(
                    Raised::Asked,
                    "This project is still opening. Try again when it finishes.",
                ),
            );
            return Task::none();
        }
        if self.project_ui.is_closing(&repository) {
            self.report_wait(
                Wait::ProjectClosing(repository),
                TransientNotice::warning(
                    Raised::Asked,
                    "Wait for this project to finish closing before reopening it.",
                ),
            );
            return Task::none();
        }
        if self.project_ui.closed.contains(&repository) {
            let Some(&observed) = closed_at_selection.get(&repository) else {
                self.status = Some(TransientNotice::warning(
                    Raised::Asked,
                    "The project closed while it was opening. Open it again.",
                ));
                return Task::none();
            };
            self.cancel_published_project_reopen(&repository);
            self.project_ui.reopening.insert(
                project_id,
                super::project_ui::ProjectReopenTarget {
                    repository: repository.clone(),
                    observed,
                },
            );
        }

        if self.sidebar_model.projects.is_empty() {
            self.sidebar_model.data_state = SidebarDataState::Loading;
        }
        self.project_ui
            .resolved_picks
            .insert(project_id, repository);
        self.begin_repository_load(checkout, project_id, true, Some(kind))
    }

    pub(super) fn repository_loaded(
        &mut self,
        open_cards: bool,
        project_id: ProjectId,
        generation: u64,
        result: Result<Box<LoadedRepository>, repository_load::RepositoryLoadError>,
    ) -> Handled {
        if self.repository_load.generations.get(&project_id) != Some(&generation) {
            return ControlFlow::Break(Task::none());
        }
        let result = result.and_then(|loaded| {
            if open_cards && let Some(key) = self.project_ui.resolved_picks.get(&project_id) {
                if *key != loaded.project.repository {
                    return Err("The selected folder changed projects. Open it again.".into());
                }
                let target = self
                    .project_ui
                    .reopening
                    .get(&project_id)
                    .filter(|target| target.repository == *key);
                let shared_closed = self.workspace_model.closed_projects.contains(key);
                if self.project_ui.removing.contains_key(key)
                    || (self.project_ui.closed.contains(key) && target.is_none())
                    || (shared_closed
                        && !target
                            .and_then(|target| target.observed)
                            .is_some_and(|observed| {
                                observed.registry == self.workspace_model.identity
                            }))
                {
                    return Err("The project closed while it was opening. Open it again.".into());
                }
            }
            Ok(loaded)
        });
        let result = match result {
            Ok(loaded) if open_cards && self.workspace_write_held() => {
                self.project_ui.held_repository_opens.insert(
                    project_id,
                    HeldOpen {
                        registry: self.workspace_model.identity,
                        generation,
                        loaded,
                    },
                );
                return ControlFlow::Break(Task::none());
            }
            result => result,
        };
        if open_cards {
            self.project_ui.resolved_picks.remove(&project_id);
        }
        let Ok(shared_repository) = self.finish_shared_checkout(project_id, &result) else {
            return ControlFlow::Break(Task::none());
        };
        self.refresh_ui.projects.remove(&project_id);
        if result.is_ok() {
            self.refresh_ui.gone.remove(&project_id);
        }
        if shared_repository.is_some()
            && result
                .as_ref()
                .is_ok_and(|loaded| loaded.repository.is_some())
        {
            self.refresh_ui.forget_project(project_id);
        } else {
            match &result {
                Ok(loaded) => self.refresh_ui.finished_github(project_id, &loaded.github),
                Err(_) => self.refresh_ui.finished(project_id, false),
            }
        }
        let mut task = Task::none();
        match result {
            Ok(mut loaded) => 'loaded: {
                let repository = &loaded.project.repository;
                if open_cards
                    && self
                        .project_ui
                        .reopening
                        .get(&project_id)
                        .is_some_and(|target| target.repository == *repository)
                {
                    // Only the validated picker load may lift the tombstone.
                    // Background reads still see the project as closed.
                    self.project_ui.closed.remove(repository);
                } else if self.project_ui.closed.contains(repository) {
                    self.teardown_project_runtime(project_id);
                    self.sync_review_request_tracking();
                    return ControlFlow::Break(Task::none());
                }
                self.forget_shared_checkout(repository);
                loaded.name_from_checkout &= !self.project_ui.given_names.contains(repository);
                if !loaded.name_from_checkout {
                    // A read from a linked worktree can lack a backlink to a
                    // separate primary, and the person can have named the
                    // project. Keep the name it already has.
                    let learned = self
                        .workspace_model
                        .project(repository)
                        .map(|project| &project.name)
                        .into_iter()
                        .chain(
                            self.sidebar_model
                                .projects
                                .iter()
                                .filter(|project| project.repository == *repository)
                                .map(|project| &project.name),
                        )
                        .find(|name| **name != loaded.project.name);
                    if let Some(name) = learned {
                        loaded.project.name.clone_from(name);
                    }
                }
                let pr_request = if let GitHubAvailability::Ready {
                    repository_key,
                    pull_requests,
                    read,
                } = &loaded.github
                {
                    let key = repository_key.clone();
                    let worktrees = loaded
                        .worktrees
                        .iter()
                        .map(|(record, _)| (record.clone(), None))
                        .collect::<Vec<_>>();
                    let recent = pull_requests
                        .iter()
                        .map(|(pr, _)| pr.clone())
                        .collect::<Vec<_>>();
                    Some((
                        key,
                        worktrees,
                        recent,
                        *read,
                        loaded.head_repositories.clone(),
                    ))
                } else {
                    None
                };
                let worktree = loaded
                    .repository
                    .as_ref()
                    .and_then(|repository| repository.worktree_root.clone())
                    .or_else(|| {
                        loaded
                            .worktrees
                            .first()
                            .map(|(record, _)| record.path.clone())
                    })
                    .unwrap_or_else(|| loaded.project.repository.clone());
                // Reconcile before publishing either durable records or
                // widget IDs. Concurrent adds have independent request
                // IDs but still describe the same repository. A project read
                // under its own key stays on its row, even when the repository
                // is also open under the other key it can have.
                let on_its_row = self
                    .sidebar_model
                    .project(project_id)
                    .is_some_and(|row| row.repository == loaded.project.repository);
                if let Some(existing) =
                    self.sidebar_model.projects.iter_mut().find(|project| {
                        if project.id == project_id {
                            return false;
                        }
                        project.repository == loaded.project.repository
                            || !on_its_row
                                && (loaded.repository.as_ref().is_some_and(|repository| {
                                    project.repository_id == repository.id
                                }) || project.worktrees.iter().any(|known| {
                                    loaded
                                        .worktrees
                                        .iter()
                                        .any(|(record, _)| record.id == known.id)
                                }))
                    })
                {
                    // A load of that project which began after this
                    // one lists the repository more recently, whether
                    // it has landed yet or not, and it is also how a
                    // deletion is followed up. This listing may still
                    // name a worktree removed since, by this window or
                    // anyone else, so adding from it could bring one
                    // back, open; and the row's reloading or failed
                    // state is that newer load's to settle.
                    let superseded = self
                        .repository_load
                        .generations
                        .get(&existing.id)
                        .is_some_and(|&latest| latest > generation);
                    let mut found = None;
                    let listed = if superseded {
                        &[][..]
                    } else {
                        // An earlier read couldn't find the main checkout this
                        // one did, and listed the key in its place, or the one
                        // it knew has moved here.
                        let primary = loaded
                            .relocated_checkout()
                            .filter(|_| {
                                existing.repository == loaded.project.repository
                                    && (!existing.is_relocated()
                                        || (loaded.missing_checkout.is_some()
                                            && loaded.missing_checkout == existing.primary))
                            })
                            .map(Path::to_path_buf);
                        if let Some(primary) = primary {
                            if let Some(session) = &self.session {
                                session.save_worktrees(
                                    worktree_ui::retired_key_row(existing).into_iter().chain(
                                        existing
                                            .primary
                                            .as_deref()
                                            .filter(|path| *path != existing.repository)
                                            .and_then(|path| {
                                                worktree_ui::retired_main_row(existing, path)
                                            }),
                                    ),
                                );
                            }
                            let left = existing.primary.replace(primary.clone());
                            existing.worktrees.retain(|row| {
                                // One opened beside the old one comes back
                                // below, where its record opens too.
                                row.path != existing.repository
                                    && Some(&row.path) != left.as_ref()
                                    && row.path != primary
                            });
                            found = Some(existing.repository.clone());
                        }
                        // This read reached the same repository, so
                        // whatever an earlier failure recorded about
                        // the row it landed on no longer holds.
                        existing.unreachable = None;
                        existing.unreachable_detail = None;
                        existing.reloading = false;
                        self.sidebar_state.clear_project_error_details(existing.id);
                        if loaded.name_from_checkout
                            && existing.repository == loaded.project.repository
                            && existing.name != loaded.project.name
                        {
                            existing.set_name(loaded.project.name.clone());
                            if let Some(session) = &self.session {
                                session.save_project(ProjectState {
                                    id: existing.id,
                                    kind: existing.kind,
                                    ..loaded.project.clone()
                                });
                            }
                        }
                        &loaded.worktrees[..]
                    };
                    for (record, status) in listed {
                        if existing.worktrees.iter().any(|known| known.id == record.id)
                            // Read from a linked worktree, which can't always
                            // name the main checkout already known here.
                            || (existing.is_relocated() && record.path == existing.repository)
                        {
                            continue;
                        }
                        // A newly created linked worktree can be added
                        // without replacing fresher status/PR data,
                        // pending operations, or cached project chrome.
                        if let Some(session) = &self.session {
                            // Git lists no copy of the main checkout, so one
                            // has a row only until the next read. Saved open,
                            // a start could take it for the main checkout;
                            // closed, it still says whose its panes are.
                            let copy = existing.is_relocated()
                                && loaded.relocated_checkout() == Some(record.path.as_path())
                                && existing.primary.as_ref() != Some(&record.path);
                            let existence = if copy {
                                project_ui::removed_existence("copy of the main checkout")
                            } else {
                                Existence::Open
                            };
                            session.save_worktrees([worktree_ui::worktree_state(
                                existing.id,
                                record,
                                existence,
                            )]);
                        }
                        existing
                            .worktrees
                            .push(SidebarWorktree::from_repository(record, status.as_ref()));
                    }
                    let existing_id = existing.id;
                    if !superseded {
                        self.refresh_ui.gone.remove(&existing_id);
                    }
                    // The project was open as a folder; its own row reads the
                    // repository it has become.
                    let becomes_git = (existing.kind == ProjectKind::Folder
                        && loaded.project.kind == ProjectKind::Git
                        && existing.repository == loaded.project.repository)
                        .then(|| existing.repository.clone());
                    if let Some(repository) = shared_repository {
                        self.shared_project_recovery.remember_alias(
                            repository.clone(),
                            existing_id,
                            &existing.repository,
                        );
                        task = self.defer_repository_reconciliation(repository);
                    }
                    self.teardown_project_runtime(project_id);
                    self.sync_review_request_tracking();
                    self.sync_worktree_operation_rows();
                    self.sidebar_model.data_state = SidebarDataState::Ready;
                    if open_cards && !self.refuse_in_deleting_worktree(&worktree) {
                        task = self.open_chosen_project(worktree);
                    }
                    // Publishing the reopened project below reads the
                    // rows before the projection after this update,
                    // and the new row may already hold the pane just
                    // opened.
                    self.refresh_sidebar_channels();
                    let folder_owners = self.refresh_sidebar_worktree_panes();
                    // What is read about that project from here on starts from
                    // its main checkout too.
                    let reread = found.map_or_else(Task::none, |repository| {
                        self.begin_repository_load(
                            repository,
                            existing_id,
                            false,
                            Some(ProjectKind::Git),
                        )
                    });
                    task = Task::batch([task, folder_owners, reread]);
                    if open_cards {
                        // The picker can resolve to a project already in this
                        // window. Finish the explicit reopen against that row;
                        // the provisional id never gets a row of its own.
                        if let Some(repository) = self.project_ui.reopening.remove(&project_id) {
                            self.project_ui.reopening.insert(existing_id, repository);
                        }
                        self.publish_loaded_workspace_project(existing_id);
                    }
                    if let Some(repository) = becomes_git {
                        let read = self.begin_repository_load(
                            repository,
                            existing_id,
                            false,
                            Some(ProjectKind::Git),
                        );
                        task = Task::batch([task, read]);
                    }
                    // What the project adds, such as its new worktree
                    // rows and the selection moving to one, is
                    // projected after this update like any other.
                    break 'loaded;
                }
                if let Some(session) = &self.session {
                    session.save_project(loaded.project.clone());
                    session.save_worktrees(loaded.worktrees.iter().map(|(record, _)| {
                        worktree_ui::worktree_state(loaded.project.id, record, Existence::Open)
                    }));
                    if loaded.relocated_checkout().is_some() {
                        session.save_worktrees(
                            self.sidebar_model
                                .project(project_id)
                                .and_then(worktree_ui::retired_key_row),
                        );
                    }
                }
                if let Some(repository) = shared_repository {
                    self.shared_project_recovery.remember_alias(
                        repository,
                        project_id,
                        &loaded.project.repository,
                    );
                }
                let worktrees = loaded
                    .worktrees
                    .iter()
                    .map(|(record, status)| {
                        let mut row = SidebarWorktree::from_repository(record, status.as_ref());
                        row.head_repository = loaded.head_repositories.get(&record.id).cloned();
                        row
                    })
                    .collect();
                let pull_requests = match &loaded.github {
                    GitHubAvailability::Ready {
                        pull_requests,
                        read,
                        ..
                    } => pull_requests
                        .iter()
                        .map(|(pull_request, _)| {
                            SidebarPullRequest::from_github(loaded.project.id, pull_request)
                                .read_by(*read)
                        })
                        .collect(),
                    _ => self
                        .sidebar_model
                        .projects
                        .iter()
                        .find(|project| project.id == project_id)
                        .map(|project| project.display_pull_requests().to_vec())
                        .unwrap_or_default(),
                };
                let mut sidebar_project = SidebarProject::new(
                    loaded.project.id,
                    loaded
                        .repository
                        .as_ref()
                        .map_or(RepositoryId(loaded.project.id.as_uuid()), |repository| {
                            repository.id
                        }),
                    loaded.project.name.clone(),
                    loaded.project.repository.clone(),
                    worktrees,
                    pull_requests,
                )
                .with_kind(loaded.project.kind);
                sidebar_project.primary.clone_from(&loaded.primary);
                sidebar_project.github_ready = loaded.github.repository_key().is_some();
                sidebar_project.github_refusal = match &loaded.github {
                    // GitHub hasn't answered this load yet, so the last
                    // reason stands rather than flickering away.
                    GitHubAvailability::Loading { .. } => self
                        .sidebar_model
                        .project(project_id)
                        .and_then(|project| project.github_refusal),
                    answered => crate::sidebar::GitHubRefusal::of(answered),
                };
                if let GitHubAvailability::Ready { read, .. } = &loaded.github {
                    apply_attached_worktree_prs(&mut sidebar_project, &loaded.worktrees, &[]);
                    self.refresh_ui.listed_at_time(
                        project_id,
                        read.map_or_else(unix_ms, |read| read.at_unix_ms),
                    );
                }
                if !sidebar_project.github_ready {
                    sidebar_project.revoke_github();
                }
                sidebar_project.github_status = if loaded.project.kind == ProjectKind::Folder {
                    "Folder project".into()
                } else {
                    loaded.github.label().into()
                };
                self.update_review_binding(
                    project_id,
                    &loaded.github,
                    loaded.review_binding.clone(),
                );
                self.repository_load
                    .github_availability
                    .insert(project_id, loaded.github.clone());
                let avatar = self.project_ui.project_avatar_task(
                    &mut sidebar_project,
                    &loaded.github,
                    loaded.review_binding.as_ref(),
                );
                if let Some(existing) = self
                    .sidebar_model
                    .projects
                    .iter_mut()
                    .find(|project| project.id == loaded.project.id)
                {
                    *existing = sidebar_project;
                } else {
                    self.sidebar_model.projects.push(sidebar_project);
                }
                self.show_listed_pull_requests(project_id, &loaded.github);
                self.order_sidebar_projects();
                self.sync_worktree_operation_rows();
                self.seed_loaded_worktree_paths(&loaded.canonical_paths);
                self.sidebar_model.data_state = SidebarDataState::Ready;
                let pr_enrichment =
                    if let Some((key, worktrees, recent, read, head_repositories)) = pr_request {
                        let expected = self
                            .sidebar_model
                            .projects
                            .iter()
                            .find(|project| project.id == project_id)
                            .map(|project| {
                                project
                                    .worktrees
                                    .iter()
                                    .map(|row| (row.id, row.pull_request().cloned()))
                                    .collect::<HashMap<_, _>>()
                            })
                            .unwrap_or_default();
                        let cancellation = self
                            .repository_load
                            .pr_cancellations
                            .get(&project_id)
                            .cloned()
                            .unwrap_or_default();
                        let request_worktrees = worktrees.clone();
                        let request_recent = recent.clone();
                        cosmic::task::future(async move {
                            let mut archived = tokio::task::spawn_blocking(move || {
                                attached_worktree_pull_requests(
                                    &GitHubService::system("gh"),
                                    &key,
                                    &request_worktrees,
                                    &request_recent,
                                    &head_repositories,
                                    &cancellation,
                                )
                            })
                            .await
                            .unwrap_or_default();
                            show_as_listed(&mut archived.associations, recent.iter(), read);
                            Message::AttachedWorktreePrsResolved {
                                project_id,
                                generation,
                                worktrees,
                                recent,
                                archived: archived.associations,
                                expected,
                            }
                        })
                    } else {
                        Task::none()
                    };
                // Restored pull request cards could not name their
                // pull request until this project's GitHub state and
                // sidebar entry both existed.
                self.observe_git_repository(&loaded, generation);
                let pending = Task::batch([
                    self.open_pending_pull_requests(project_id),
                    self.prune_pull_request_refs(project_id),
                    self.update_review_requests(review_request_ui::Action::Tick),
                ]);
                if open_cards {
                    if !self.refuse_in_deleting_worktree(&worktree) {
                        task = self.open_chosen_project(worktree);
                    }
                } else if let Some(active) = self.active_workspace.clone()
                    && self.project_owns_active_scope(project_id, &active)
                {
                    // Discovery can resolve legacy launch directories
                    // into distinct worktrees after session restoration.
                    // Only the project holding the scope can move it,
                    // and re-selecting resolves every card's owner.
                    task = if let Some(channel) = self.durable.active_channel {
                        self.unasked(|app| app.select_channel(channel))
                    } else if self.passive_owners_need_resolution(&active) {
                        self.unasked(|app| app.read_passive_owners(project_id, generation, active))
                    } else {
                        Task::none()
                    };
                }
                // Every window shares which projects exist, and a
                // channel the shared model named in this repository
                // could not be adopted until the project existed here.
                self.publish_loaded_workspace_project(project_id);
                task = Task::batch([
                    task,
                    pending,
                    pr_enrichment,
                    avatar,
                    if open_cards {
                        self.reconcile_workspace_model_for_repository(&loaded.project.repository)
                    } else {
                        self.defer_repository_reconciliation(loaded.project.repository.clone())
                    },
                ]);
            }
            Err(error) => {
                if let Some(target) = self.project_ui.reopening.remove(&project_id) {
                    self.cancel_published_project_reopen(&target.repository);
                }
                let unavailable = GitHubAvailability::Failed {
                    detail: error.summary.clone(),
                };
                if let Some(project) = self
                    .sidebar_model
                    .projects
                    .iter_mut()
                    .find(|project| project.id == project_id)
                {
                    project.github_status = unavailable.label().into();
                }
                self.repository_load
                    .github_availability
                    .insert(project_id, unavailable);
                let returning = self
                    .refresh_ui
                    .returning_read_failed(project_id, Instant::now());
                let row = self.sidebar_model.project(project_id);
                // The row says why already, and goes on saying it while its
                // folder is tried again by itself or whenever the window is used.
                let said = row.is_some_and(|project| project.unreachable.is_some());
                if returning != Some(true) && (open_cards || !said) {
                    let message = match row {
                        Some(project) => {
                            format!("Couldn't read {}. It stays in the sidebar.", project.name)
                        }
                        // A folder just picked has no row yet.
                        None if open_cards => "Couldn't open the folder.".to_owned(),
                        None => "Couldn't read one of your projects. It stays in the sidebar."
                            .to_owned(),
                    };
                    self.status = Some(TransientNotice::failure(
                        Raised::asked_if(open_cards),
                        message,
                        error.cause.as_deref().unwrap_or(&error.summary),
                    ));
                }
                finish_repository_load_failure(&mut self.sidebar_model, project_id, error);
                let look = if returning.is_none() {
                    self.look_for_unread_project(project_id)
                } else {
                    Task::none()
                };
                task = Task::batch([self.apply_closed_project_tombstones(), look]);
            }
        }
        ControlFlow::Continue(task)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_model::ModelEdit;

    #[test]
    fn local_separate_git_directory_uses_the_primary_checkout_name() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let primary = root.join("primary");
        let metadata = root.join("metadata");
        let linked = root.join("linked");
        let git = |directory: &Path, args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(directory)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(
            &root,
            &[
                "init",
                "--template=",
                "--separate-git-dir",
                "metadata",
                "primary",
            ],
        );
        git(&primary, &["commit", "--allow-empty", "-m", "initial"]);
        git(&primary, &["worktree", "add", "--detach", "../linked"]);
        let nested = primary.join("src");
        std::fs::create_dir(&nested).unwrap();

        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        let settle = |app: &mut Cagents, path: &Path, id, generation, open_cards| {
            let loaded =
                load_repository_checkout(path, Some(id), &CancellationToken::new()).unwrap();
            assert_eq!(loaded.project.repository, metadata);
            app.repository_load.generations.insert(id, generation);
            drop(app.update(Message::RepositoryLoaded {
                open_cards,
                project_id: id,
                generation,
                result: Ok(Box::new(loaded)),
            }));
        };
        settle(&mut app, &linked, project, 1, false);
        assert_eq!(app.sidebar_model.project(project).unwrap().name, "metadata");
        settle(&mut app, &nested, ProjectId::new(), 2, true);
        assert_eq!(app.sidebar_model.projects.len(), 1);
        let row = app.sidebar_model.project(project).unwrap();
        assert_eq!(row.name, "primary");
        assert!(row.is_primary_worktree(&primary));
        assert!(row.worktrees.iter().all(|row| row.path != metadata));
        // The row is read again from the checkout just found.
        assert!(row.reloading);
        settle(&mut app, &linked, project, 3, false);
        assert_eq!(app.sidebar_model.project(project).unwrap().name, "primary");

        git(&primary, &["config", "core.worktree", "../primary"]);
        let reopened = load_repository_checkout(&linked, None, &CancellationToken::new()).unwrap();
        assert_eq!(reopened.project.name, "primary");
    }

    /// Another window and a restart have only the project's key to read it by.
    #[test]
    fn a_project_with_a_separate_git_directory_is_read_again_by_its_key() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args([
                "init",
                "--template=",
                "--separate-git-dir",
                "metadata",
                "primary",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let (primary, metadata) = (root.join("primary"), root.join("metadata"));
        let read = || load_repository_checkout(&metadata, None, &CancellationToken::new());

        // One saved by an older version says how to bring it back.
        let refusal = read().err().unwrap();
        assert!(
            refusal
                .summary
                .contains("Open the main folder as a project"),
            "{}",
            refusal.summary
        );
        let picked = crate::project_location::discover_checkout(&primary).unwrap();
        assert_eq!(picked.key, metadata);
        let again = read().unwrap();
        assert_eq!(again.project.name, "primary");
        assert_eq!(again.primary, Some(primary.clone()));
        assert_eq!(again.worktrees[0].0.path, primary);
    }

    /// A submodule's Git directory names its checkout in `core.worktree`.
    /// Older versions listed and saved the directory as the main checkout.
    #[test]
    fn a_separate_main_checkout_replaces_its_saved_git_directory_row() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let [primary, metadata, linked] =
            ["primary", "metadata", "linked"].map(|name| root.join(name));
        let git = |directory: &Path, args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(directory)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(
            &root,
            &[
                "init",
                "--template=",
                "--separate-git-dir",
                "metadata",
                "primary",
            ],
        );
        git(&primary, &["commit", "--allow-empty", "-m", "initial"]);
        git(&primary, &["worktree", "add", "--detach", "../linked"]);
        git(&primary, &["config", "core.worktree", "../primary"]);

        let mut app = super::super::tests::context_inspector_test_app(false);
        let id = ProjectId::new();
        let old = SidebarWorktree::from_durable(
            crate::repository::stable_worktree_id(&metadata),
            metadata.clone(),
            Some("main".into()),
        );
        let (session, _) = SessionRuntime::open(
            root.join("window.sqlite3"),
            crate::model::BootId::new("separate-main-checkout"),
        )
        .unwrap();
        let store = session.operation_store();
        session.save_project(ProjectState {
            id,
            generation: 0,
            name: "metadata".into(),
            repository: metadata.clone(),
            kind: ProjectKind::Git,
            existence: Existence::Open,
        });
        session.save_worktrees([WorktreeState {
            id: old.id,
            project_id: id,
            generation: 0,
            path: metadata.clone(),
            branch: old.branch.clone(),
            existence: Existence::Open,
        }]);
        app.session = Some(session);
        app.sidebar_model.projects.push(SidebarProject::new(
            id,
            RepositoryId(id.as_uuid()),
            "metadata".into(),
            metadata.clone(),
            vec![old.clone()],
            Vec::new(),
        ));
        let settle = |app: &mut Cagents, path: &Path, generation| {
            let loaded =
                load_repository_checkout(path, Some(id), &CancellationToken::new()).unwrap();
            app.repository_load.generations.insert(id, generation);
            drop(app.update(Message::RepositoryLoaded {
                open_cards: false,
                project_id: id,
                generation,
                result: Ok(Box::new(loaded)),
            }));
        };
        settle(&mut app, &metadata, 1);

        let project = app.sidebar_model.project(id).unwrap();
        assert_eq!(project.name, "primary");
        assert_eq!(project.folder(), primary);
        assert!(project.is_primary_worktree(&primary) && project.is_relocated());
        assert_eq!(
            project
                .worktrees
                .iter()
                .map(|row| row.path.as_path())
                .collect::<Vec<_>>(),
            [primary.as_path(), linked.as_path()]
        );
        app.session
            .as_ref()
            .unwrap()
            .flush(std::time::Duration::from_secs(5))
            .unwrap();
        let retired = store.load_worktree(old.id).unwrap().unwrap();
        assert_eq!(retired.path, metadata);
        assert!(!retired.existence.is_open());
        let saved = store
            .load_worktree(crate::repository::stable_worktree_id(&primary))
            .unwrap()
            .unwrap();
        assert!(saved.existence.is_open());
        // The next start knows the main checkout from its saved row.
        let state = ProjectState {
            id,
            generation: 0,
            name: "primary".into(),
            repository: metadata.clone(),
            kind: ProjectKind::Git,
            existence: Existence::Open,
        };
        let rows = [&linked, &primary].map(|path| {
            SidebarWorktree::from_durable(crate::model::WorktreeId::new(), path.clone(), None)
        });
        assert_eq!(
            saved_primary(&state, rows.iter().map(|row| row.path.as_path())),
            Some(primary.clone())
        );
        // One saved beside the Git directory's own row closes that row then.
        let mut saved = [&metadata, &linked, &primary].map(|path| WorktreeState {
            id: crate::model::WorktreeId::new(),
            project_id: id,
            generation: 3,
            path: path.clone(),
            branch: None,
            existence: Existence::Open,
        });
        let retired =
            worktree_ui::retire_key_rows(std::slice::from_ref(&state), saved.as_mut_slice());
        assert_eq!(retired, saved[..1]);
        assert!(!saved[0].existence.is_open());
        assert!(saved[1..].iter().all(|row| row.existence.is_open()));

        // With nothing left to name it, no chat starts among Git's own data.
        git(&primary, &["config", "--unset", "core.worktree"]);
        settle(&mut app, &linked, 2);
        assert!(app.sidebar_model.project(id).unwrap().lacks_main_checkout());
        drop(app.new_native_chat(crate::agent::Provider::Codex, Some(metadata.clone())));
        assert_eq!(
            app.status.as_ref().map(|notice| notice.message.as_str()),
            Some(crate::project_location::NO_MAIN_CHECKOUT)
        );
        // Moving a draft out still asks which account it would have used.
        assert!(
            app.new_draft_session(crate::agent::Provider::Codex, metadata.clone())
                .is_ok()
        );
    }

    #[test]
    fn a_repository_load_publishes_once_after_workspace_reopening() {
        for open_cards in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().canonicalize().unwrap();
            let project = ProjectId::new();
            let loaded = load_project(
                &path,
                Some(project),
                CancellationToken::default(),
                true,
                Some(ProjectKind::Folder),
            )
            .unwrap();
            let repository = loaded.project.repository.clone();
            let registry = uuid::Uuid::new_v4();
            app.workspace_model.identity = registry;
            app.repository_load.generations.insert(project, 1);
            let (send, queued) = workspace_model_sync::test_model_channel();
            app.workspace_model_tx = send;
            let prior = app.active_workspace.clone();
            app.set_workspace_reopening(Some(shared_views::WorkspaceReopening::Unverified));

            drop(app.update(Message::RepositoryLoaded {
                open_cards,
                project_id: project,
                generation: 1,
                result: Ok(Box::new(loaded)),
            }));
            assert!(queued.try_recv().is_err());
            assert_eq!(app.sidebar_model.project(project).is_some(), !open_cards);
            assert_eq!(app.active_workspace, prior);
            assert!(
                app.durable
                    .channels
                    .iter()
                    .all(|channel| channel.project_id != project)
            );

            app.set_workspace_reopening(None);
            drop(app.resume_workspace_project_writes());
            assert!(app.sidebar_model.project(project).is_some());
            if open_cards {
                assert_eq!(app.active_workspace.as_ref(), Some(&path));
                assert_eq!(
                    app.durable
                        .channels
                        .iter()
                        .filter(|row| row.project_id == project)
                        .count(),
                    1
                );
            }
            let edits: Vec<_> = std::iter::from_fn(|| queued.try_recv().ok()).collect();
            let opens = edits.iter().filter(|edit| {
                matches!(edit, ModelEdit::OpenProject { repository: opening, .. } if *opening == repository)
            }).count();
            assert!(opens > 0);
            if !open_cards {
                assert_eq!(opens, 1);
            }
            drop(app.resume_workspace_project_writes());
            assert!(queued.try_recv().is_err());
        }
    }
}
