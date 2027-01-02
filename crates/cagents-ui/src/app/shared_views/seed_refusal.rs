//! A definitive seed refusal waits for an explicit offer, not another snapshot.
use super::*;

pub(in crate::app) const RETRY_ID: &str = "shared-views.retry-seeds";

/// Whether a view seed failure came from a transient connection/transport outage
/// (such as during a daemon swap) rather than a definitive registry refusal of
/// the view payload. Transient failures retry automatically once reconnected.
pub(in crate::app) fn is_transient_seed_failure(error: &str) -> bool {
    error == "The workspace connection is unavailable"
        || error == crate::workspace_model::REGISTRY_UNAVAILABLE
        || error.contains("request queue is closed")
}

impl Cagents {
    pub(in crate::app) fn has_refused_view_seeds(&self) -> bool {
        !self.shared_views.seed_failures.is_empty()
    }

    pub(in crate::app) fn can_retry_view_seeds(&self) -> bool {
        self.has_refused_view_seeds()
            && !self.workspace_write_held()
            && !self
                .shared_views
                .seed_failures
                .keys()
                .any(|scope| self.shared_views.seeding.contains(scope))
    }

    pub(in crate::app) fn forget_view_seed(&mut self, scope: &Scope) {
        self.shared_views.seed_failures.remove(scope);
        self.shared_views.transient_seed_failures.remove(scope);
        self.shared_views.seeding.remove(scope);
        self.shared_views.seed_attempts.remove(scope);
        self.shared_views.deferred_seed_publications.remove(scope);
        self.shared_views.seeded_alias_layouts.remove(scope);
    }

    /// Forgets the view of channel `id`, which is retiring. Still listed as
    /// that view's, a pane shown somewhere else would be published as this
    /// window's own move out of it, which the registry refuses.
    pub(in crate::app) fn forget_channel_view(&mut self, id: ChannelId) {
        let scope = Scope::Channel(id);
        self.forget_view_seed(&scope);
        self.shared_views.baseline.remove(&scope);
    }

    pub(in crate::app) fn forget_project_view_seeds(&mut self, repository: &Path) {
        let belongs = |scope: &Scope| matches!(scope, Scope::Worktree { repository: owner, .. } if owner == repository);
        self.shared_views
            .seed_failures
            .retain(|scope, _| !belongs(scope));
        self.shared_views
            .transient_seed_failures
            .retain(|scope| !belongs(scope));
        self.shared_views.seeding.retain(|scope| !belongs(scope));
        self.shared_views
            .seed_attempts
            .retain(|scope, _| !belongs(scope));
        self.shared_views
            .deferred_seed_publications
            .retain(|scope| !belongs(scope));
        self.shared_views
            .seeded_alias_layouts
            .retain(|scope, _| !belongs(scope));
    }

    pub(in crate::app) fn refuse_view_seed(
        &mut self,
        scope: Scope,
        attempt: uuid::Uuid,
        error: String,
    ) -> bool {
        if self.shared_views.seed_attempts.get(&scope) != Some(&attempt) {
            return false;
        }
        self.shared_views.seed_attempts.remove(&scope);
        if !self.shared_views.seeding.remove(&scope) {
            return false;
        }
        if is_transient_seed_failure(&error) {
            self.shared_views
                .transient_seed_failures
                .insert(scope.clone());
        } else {
            self.shared_views.transient_seed_failures.remove(&scope);
        }
        self.shared_views.seed_failures.insert(scope, error);
        true
    }

    /// Clears seed failures caused by transient connection/transport outages so
    /// the next writable reconciliation retries them automatically instead of
    /// leaving the scope permanently poisoned.
    pub(in crate::app) fn clear_transient_seed_failures(&mut self) {
        let transient = std::mem::take(&mut self.shared_views.transient_seed_failures);
        self.shared_views
            .seed_failures
            .retain(|scope, error| !transient.contains(scope) && !is_transient_seed_failure(error));
    }

    pub(in crate::app) fn retry_view_seeds(&mut self) {
        if !self.can_retry_view_seeds() {
            return;
        }
        // Open publication only during this synchronous explicit offer. Keep
        // the reasons until receipts settle, so in-flight retries keep a notice.
        let failed = std::mem::take(&mut self.shared_views.seed_failures);
        self.publish_view_changes();
        for (scope, error) in failed {
            self.shared_views
                .seed_failures
                .entry(scope)
                .or_insert(error);
        }
    }

    /// Offers one refused `scope` again, whatever other scopes' retries are
    /// still in flight. Like `retry_view_seeds`, it keeps the refusal's
    /// reason until the new seed's receipt settles it.
    pub(in crate::app) fn retry_view_seed(&mut self, scope: &Scope) {
        if self.shared_views.seeding.contains(scope) {
            return;
        }
        let Some(error) = self.shared_views.seed_failures.remove(scope) else {
            return;
        };
        // Other refused scopes stay refused: no seed of theirs goes with it.
        self.publish_view_changes();
        self.shared_views
            .seed_failures
            .entry(scope.clone())
            .or_insert(error);
    }

    /// Whether `scope` has loaded into the shared workspace since a refusal,
    /// or this window has no shared workspace to load it into.
    pub(in crate::app) fn view_seed_loaded(&self, scope: &Scope) -> bool {
        self.shared_views.registry_unavailable
            || (self.shared_views.initialized.contains(scope)
                && !self.shared_views.seeding.contains(scope)
                && !self.shared_views.seed_failures.contains_key(scope))
    }

    pub(in crate::app) fn seed_scope_name(&self, scope: &Scope) -> String {
        self.view_scope_name(scope).unwrap_or_else(|| {
            match scope {
                Scope::Channel(_) => "this channel",
                Scope::Worktree { .. } => "this project",
            }
            .into()
        })
    }

    /// What this window calls `scope`'s channel or project, if it has it.
    pub(in crate::app) fn view_scope_name(&self, scope: &Scope) -> Option<String> {
        match scope {
            Scope::Channel(id) => self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == *id)
                .map(|channel| {
                    super::super::channel_ui::channel_display_title(
                        channel,
                        self.sidebar_model.project(channel.project_id),
                    )
                    .into_owned()
                }),
            Scope::Worktree { repository, .. } => self
                .sidebar_model
                .projects
                .iter()
                .find(|project| project.repository == *repository)
                .map(|project| project.name.clone()),
        }
    }

    pub(in crate::app) fn refused_view_seeds_notice(&self) -> Option<Element<'_, Message>> {
        if !self.has_refused_view_seeds() {
            return None;
        }
        let severity = NoticeSeverity::Warning;
        let mut failures = self
            .shared_views
            .seed_failures
            .iter()
            .map(|(scope, error)| (self.seed_scope_name(scope), error))
            .collect::<Vec<_>>();
        failures.sort_by(|(name, error), (other_name, other_error)| {
            name.cmp(other_name).then(error.cmp(other_error))
        });
        let mut body = Vec::new();
        for (name, error) in failures {
            body.push(notice_body(format!(
                "Panes in {name} aren't shared with your other windows"
            )));
            body.push(notice_detail(error.as_str()));
        }
        if self.workspace_write_held() {
            body.push(notice_detail(crate::app::chat_ui::WAITING_FOR_WORKSPACE));
        } else if self.can_retry_view_seeds() {
            body.push(notice_surface_action(
                CommonAction::TryAgain.label(),
                "Try sharing this channel's panes with other windows again",
                widget::Id::new(RETRY_ID),
                Message::RetrySharedViewSeeds,
            ));
        } else {
            body.push(notice_detail("Trying again…"));
        }
        Some(notice_surface(
            severity,
            widget::column::with_children(body)
                .spacing(space::XS)
                .width(Length::Fill)
                .into(),
            None,
        ))
    }
}
