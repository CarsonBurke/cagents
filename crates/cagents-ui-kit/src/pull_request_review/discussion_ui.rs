//! Shared discussion state and widgets for the workspace and standalone editor.
use super::discussion::{Anchor, Authority, Mutation, Outcome};
use super::*;
use crate::github::{
    PullRequestConversation, PullRequestReviewThread, ReviewEvent, SubmitReviewRequest,
};
use cosmic::iced::widget::{markdown, text_editor};

#[derive(Debug, Clone)]
pub enum Action {
    Fenced {
        generation: u64,
        authority_revision: u64,
        action: Box<Action>,
    },
    Loaded {
        generation: u64,
        load: u64,
        result: Result<Arc<PullRequestConversation>, String>,
    },
    Begin(Anchor),
    /// Starts a comment on the whole of the selected file.
    BeginFile(String),
    Reply(String),
    Edit(String),
    Delete(String),
    Resolve {
        thread: String,
        resolved: bool,
    },
    ToggleThread(String),
    Composer(text_editor::Action),
    Preview,
    Cancel,
    Save,
    SaveNow,
    Reanchor,
    Reanchored {
        generation: u64,
        composer_revision: u64,
        context: ReviewContext,
        result: Result<Anchor, String>,
    },
    PrepareDiscard,
    ConfirmDiscard,
    CancelDiscard,
    Summary(text_editor::Action),
    Event(ReviewEvent),
    /// Shows or hides the review submission popover.
    ToggleReview,
    /// A press outside closed the review popover.
    CloseReview,
    /// Escape or Cancel closed the review popover: focus goes back to the
    /// control that opened it.
    DismissReview(widget::Id),
    PrepareSubmit,
    CancelSubmit,
    ConfirmSubmit,
    Finished {
        generation: u64,
        outcome: Outcome,
    },
    AcknowledgeUnknown,
    OpenLink(String),
}

pub use cagents::review_cache::Destination;

struct Composer {
    authority: Authority,
    range: Option<PullRequestRange>,
    destination: Destination,
    content: text_editor::Content<cosmic::Renderer>,
    preview: bool,
    /// What the reader wrote, parsed when they last turned to the preview.
    ///
    /// The preview takes the editor's place, so nothing reads this while they
    /// type and a keystroke parses nothing.
    markdown: Arc<[markdown::Item]>,
    /// Highlights indexed when the preview's Markdown was parsed.
    fences: crate::code_fence::Fences,
}

impl Composer {
    /// Parses what the reader has written, for its preview.
    fn parse(&mut self, theme: crate::settings::EditorSyntaxTheme) {
        self.markdown = crate::code_fence::parse(&self.content.text());
        self.fences.sync(theme, [&self.markdown]);
    }
}

#[derive(Default)]
struct FileThreads {
    leading: Vec<usize>,
    /// Preserve GitHub's order when anchors must fall back above the file.
    anchored: Vec<usize>,
    lines: HashMap<(crate::github::ReviewDiffSide, u64), Vec<usize>>,
    comments: usize,
    unresolved: usize,
}

pub(super) struct DiscussionState {
    revision: u64,
    conversation: Option<Arc<PullRequestConversation>>,
    threads: HashMap<String, FileThreads>,
    markdown: HashMap<String, Arc<[markdown::Item]>>,
    /// The fences of every comment in [`Self::markdown`].
    fences: crate::code_fence::Fences,
    expanded: BTreeSet<String>,
    composer: Option<Composer>,
    /// The submission surface is disclosed on demand rather than parked
    /// under every diff.
    review_open: bool,
    discard_confirmation: Option<(Authority, String)>,
    /// Why GitHub refused the last submission, shown inside the popover.
    submit_error: Option<String>,
    summary: text_editor::Content<cosmic::Renderer>,
    event: ReviewEvent,
    confirmation: Option<(
        Authority,
        SubmitReviewRequest,
        Vec<discussion::PendingComment>,
    )>,
    busy: bool,
    submitting: bool,
    saving_composer: bool,
    discarding: bool,
    /// The open discard confirmation was reached from the composer.
    discard_from_composer: bool,
    /// What the write in flight reports once GitHub applies it.
    applied_notice: &'static str,
    unknown: Option<String>,
    loading: bool,
    drafts_saved: bool,
    /// Fences asynchronous anchor mapping to the draft and destination it read.
    composer_revision: u64,
    cache_version: Option<String>,
}

impl Default for DiscussionState {
    fn default() -> Self {
        Self {
            revision: 0,
            conversation: None,
            threads: HashMap::new(),
            markdown: HashMap::new(),
            fences: crate::code_fence::Fences::default(),
            expanded: BTreeSet::new(),
            composer: None,
            review_open: false,
            discard_confirmation: None,
            submit_error: None,
            summary: text_editor::Content::new(),
            event: ReviewEvent::Comment,
            confirmation: None,
            busy: false,
            submitting: false,
            saving_composer: false,
            discarding: false,
            discard_from_composer: false,
            applied_notice: "Review updated on GitHub.",
            unknown: None,
            loading: false,
            drafts_saved: true,
            composer_revision: 0,
            cache_version: None,
        }
    }
}

impl DiscussionState {
    /// Park only local input; conversations and rendered threads reload on return.
    pub(super) fn into_draft_state(mut self) -> Self {
        Self {
            composer: self.composer.take(),
            summary: std::mem::take(&mut self.summary),
            event: self.event,
            review_open: self.review_open,
            drafts_saved: self.drafts_saved,
            cache_version: self.cache_version,
            ..Self::default()
        }
    }

    /// Highlights the fences of the comments and of the comment being
    /// written in `theme`, unless they already are.
    pub(super) fn restyle(&mut self, theme: crate::settings::EditorSyntaxTheme) {
        if self.fences.theme() != Some(theme) || self.fences.was_evicted() {
            self.fences.sync(theme, self.markdown.values());
        }
        if let Some(composer) = &mut self.composer
            && composer.preview
            && (composer.fences.theme() != Some(theme) || composer.fences.was_evicted())
        {
            composer.fences.sync(theme, [&composer.markdown]);
        }
    }

    pub(super) fn has_conversation(&self) -> bool {
        self.conversation.is_some()
    }

    pub(super) fn has_local_work(&self) -> bool {
        self.composer.is_some() || !self.summary.text().is_empty()
    }
}

impl State {
    pub(super) fn discussion_is_busy(&self) -> bool {
        self.discussion.busy
    }
    pub(super) fn drafts_need_save(&self) -> bool {
        !self.discussion.drafts_saved
    }

    pub(super) fn draft_cache_basis(&self) -> Option<String> {
        self.discussion.cache_version.clone()
    }
    pub(super) fn drafts_cache_saved(&mut self, version: Option<String>) {
        self.discussion.drafts_saved = true;
        if version.is_some() {
            self.discussion.cache_version = version;
        }
    }

    pub(super) fn local_drafts(&self) -> Option<cache::Drafts> {
        (self.discussion.has_local_work() || self.discussion.unknown.is_some()).then(|| {
            cache::Drafts {
                composer: self
                    .discussion
                    .composer
                    .as_ref()
                    .map(|composer| cache::Draft {
                        context: composer.authority.context.clone(),
                        range: composer.range.clone(),
                        destination: composer.destination.clone(),
                        body: composer.content.text(),
                    }),
                summary: self.discussion.summary.text(),
                event: self.discussion.event,
                unknown: self.discussion.unknown.clone(),
            }
        })
    }
    pub(super) fn restore_drafts(
        &mut self,
        drafts: Option<cache::Drafts>,
        version: Option<String>,
    ) {
        if self.discussion.has_local_work() {
            return;
        }
        self.discussion.cache_version = version;
        let (Some(drafts), Some(target)) = (drafts, self.target.clone()) else {
            return;
        };
        self.discussion.summary = text_editor::Content::with_text(&drafts.summary);
        self.discussion.event = drafts.event;
        self.discussion.unknown = drafts.unknown;
        self.discussion.composer = drafts.composer.map(|draft| Composer {
            authority: Authority {
                target,
                context: draft.context,
                merge_base: draft.range.as_ref().map(|range| range.merge_base.clone()),
            },
            range: draft.range,
            destination: draft.destination,
            content: text_editor::Content::with_text(&draft.body),
            preview: false,
            markdown: Arc::default(),
            fences: crate::code_fence::Fences::default(),
        });
    }

    /// Local review input and write receipts must survive until explicitly resolved.
    pub fn restart_blocker(&self) -> Option<&'static str> {
        if self.existing_checkout.busy() {
            Some(
                "Wait for checkout reconciliation to settle before closing or updating the window.",
            )
        } else if self.discussion.busy {
            Some("Wait for the GitHub review write to finish before closing the window.")
        } else if self.discussion.unknown.is_some() {
            Some(
                "Check the unresolved review write on GitHub and acknowledge its outcome before closing the window.",
            )
        } else if (self.discussion.has_local_work() && self.cache.is_none())
            || (!self.discussion.drafts_saved && self.cache.is_some())
            || self.parked_discussions.iter().any(|(_, discussion)| {
                discussion.has_local_work() && (!discussion.drafts_saved || self.cache.is_none())
            })
        {
            Some(
                "Local review drafts are not saved yet. Wait for the cache write or keep this window open until its save error is resolved.",
            )
        } else {
            None
        }
    }

    pub(super) fn block_discussion_navigation(&mut self) -> bool {
        if self.existing_checkout.busy() {
            self.notice = Some("Wait for checkout reconciliation to settle before leaving this review. You can request cancellation below.".into());
            return true;
        }
        let message = if self.cache.is_some() && !self.discussion.drafts_saved {
            Some("Wait for the local review draft to finish saving before leaving this review.")
        } else if self.discussion.busy {
            Some("Wait for the GitHub write to finish before leaving this review.")
        } else if self.discussion.unknown.is_some() {
            Some(
                "Check the unresolved write on GitHub and acknowledge its outcome before leaving this review.",
            )
        } else {
            None
        };
        if let Some(message) = message {
            self.notice = Some(message.into());
            true
        } else {
            false
        }
    }
    pub(super) fn load_discussion(&mut self) -> ActionTask {
        let Some(target) = self.target.clone() else {
            return ActionTask::none();
        };
        let Ok(key) = PullRequestKey::new(target.repository, target.pull_request.number) else {
            return ActionTask::none();
        };
        let generation = self.generation;
        let load = self.load_generation;
        let api = Arc::clone(&self.api);
        let cancellation = self.cancellation.clone();
        self.discussion.loading = true;
        ActionTask::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    api.conversation(&key, &cancellation)
                        .map(Arc::new)
                        .map_err(|error| error.reported_detail())
                })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
                super::Action::Discussion(Action::Loaded {
                    generation,
                    load,
                    result,
                })
            },
            |action| action,
        )
    }

    fn authority(&self) -> Option<Authority> {
        Some(Authority {
            target: self.target.clone()?,
            context: self.context.clone()?,
            merge_base: self.range.as_ref().map(|range| range.merge_base.clone()),
        })
    }

    /// Whether this review was verified against GitHub, so a comment can be
    /// anchored to it. A cached review read offline has no context yet.
    pub(crate) fn has_discussion_authority(&self) -> bool {
        self.target.is_some() && self.context.is_some()
    }

    /// Gives a discussion write control the reason no write can start now,
    /// such as the cached review's read-only state or a write in flight, so
    /// a disabled control says why. Every control this wraps is disabled
    /// while there is one, so the tooltip is the one that shows on a
    /// disabled control.
    fn read_only_reason<'a>(&self, control: impl Into<Element<'a, Action>>) -> Element<'a, Action> {
        match self.discussion_write_blocker() {
            Some(reason) => crate::interaction::disabled_tooltip(control, reason),
            None => control.into(),
        }
    }

    /// Why no discussion write can start now, in the order the reader can
    /// act on them; `None` while one can.
    fn discussion_write_blocker(&self) -> Option<&'static str> {
        if !self.has_discussion_authority() {
            Some(READ_ONLY_UNTIL_REFRESH)
        } else if self.load != LoadState::Ready {
            Some("Wait for the review to finish loading")
        } else if self.discussion.busy {
            Some("Wait for the GitHub write to finish")
        } else if self.discussion.unknown.is_some() {
            Some("Check the last review change on GitHub and continue first")
        } else {
            None
        }
    }

    fn can_mutate_discussion(&self) -> bool {
        self.discussion_write_blocker().is_none()
    }

    fn can_discard_draft(&self) -> bool {
        !self.discussion.busy && self.discussion.unknown.is_none()
    }

    fn send_discussion(&mut self, authority: Authority, mutation: Mutation) -> ActionTask {
        if !self.can_mutate_discussion() {
            return ActionTask::none();
        }
        self.force_conversation = true;
        self.discussion.busy = true;
        self.discussion.submitting = matches!(mutation, Mutation::Submit { .. });
        self.discussion.saving_composer = matches!(
            mutation,
            Mutation::Comment { .. }
                | Mutation::FileComment { .. }
                | Mutation::Reply { .. }
                | Mutation::Edit { .. }
        );
        self.discussion.discarding = matches!(mutation, Mutation::Discard { .. });
        self.discussion.applied_notice = match &mutation {
            Mutation::Comment { single: true, .. }
            | Mutation::FileComment { single: true, .. }
            | Mutation::Reply {
                add_to_review: false,
                ..
            } => "Comment posted to GitHub.",
            Mutation::Comment { .. } | Mutation::FileComment { .. } | Mutation::Reply { .. } => {
                "Added to your pending review."
            }
            Mutation::Edit { .. } => "Pending comment updated.",
            Mutation::Delete { .. } => "Pending comment deleted.",
            Mutation::Discard { .. } => "Pending review discarded.",
            Mutation::Resolve { resolved: true, .. } => "Thread resolved.",
            Mutation::Resolve {
                resolved: false, ..
            } => "Thread reopened.",
            Mutation::Submit { .. } => "Review submitted to GitHub.",
        };
        // A load started before this write must not install an older pending count.
        self.load_generation = self.load_generation.wrapping_add(1);
        self.refreshing = false;
        self.discussion.loading = false;
        self.pages.loading = false;
        let generation = self.generation;
        let api = Arc::clone(&self.api);
        let git = self.git.clone();
        let cancellation = self.cancellation.clone();
        ActionTask::perform(
            async move {
                let outcome = tokio::task::spawn_blocking(move || {
                    discussion::execute(
                        api.as_ref(),
                        git.as_ref(),
                        &authority,
                        &mutation,
                        &cancellation,
                    )
                })
                .await
                .unwrap_or_else(|e| Outcome::Unknown(e.to_string()));
                super::Action::Discussion(Action::Finished {
                    generation,
                    outcome,
                })
            },
            |action| action,
        )
    }

    pub(super) fn update_discussion(&mut self, action: Action) -> ActionTask {
        let text_edit = matches!(&action, Action::Composer(action) | Action::Summary(action) if action.is_edit());
        self.discussion.revision = self.discussion.revision.wrapping_add(1);
        if matches!(
            &action,
            Action::Cancel
                | Action::Begin(_)
                | Action::BeginFile(_)
                | Action::Reply(_)
                | Action::Edit(_)
                | Action::Reanchor
                | Action::AcknowledgeUnknown
        ) {
            self.discussion.composer_revision = self.discussion.composer_revision.wrapping_add(1);
        }
        if text_edit
            || matches!(
                &action,
                Action::Cancel
                    | Action::Finished { .. }
                    | Action::AcknowledgeUnknown
                    | Action::Event(_)
                    | Action::Begin(_)
                    | Action::BeginFile(_)
                    | Action::Reply(_)
                    | Action::Edit(_)
            )
        {
            self.cache_dirty = true;
            self.discussion.drafts_saved = false;
        }
        match action {
            Action::Fenced {
                generation,
                authority_revision,
                action,
            } => {
                if generation != self.generation || authority_revision != self.authority_revision {
                    return ActionTask::none();
                }
                return self.update_discussion(*action);
            }
            Action::Loaded {
                generation,
                load,
                result,
            } => {
                if generation != self.generation || load != self.load_generation {
                    return ActionTask::none();
                }
                self.discussion.loading = false;
                match result {
                    Ok(conversation) => {
                        self.discussion.threads.clear();
                        for (index, thread) in conversation.threads.iter().enumerate() {
                            let file = self
                                .discussion
                                .threads
                                .entry(thread.path.clone())
                                .or_default();
                            file.comments += thread.comments.len();
                            file.unresolved += usize::from(!thread.resolved);
                            if let Some(line) = thread.line.filter(|_| !thread.outdated) {
                                file.anchored.push(index);
                                file.lines
                                    .entry((thread.side, line))
                                    .or_default()
                                    .push(index);
                            } else {
                                file.leading.push(index);
                            }
                        }
                        self.discussion.markdown = conversation
                            .threads
                            .iter()
                            .flat_map(|t| &t.comments)
                            .filter_map(|c| {
                                c.id.as_ref()
                                    .map(|id| (id.clone(), crate::code_fence::parse(&c.body)))
                            })
                            .collect();
                        self.discussion
                            .fences
                            .sync(self.syntax_theme, self.discussion.markdown.values());
                        self.discussion.conversation = Some(conversation);
                    }
                    Err(error) => {
                        self.notice = Some(format!("Could not load review discussion. {error}"))
                    }
                }
            }
            Action::Finished {
                generation,
                outcome,
            } => {
                if generation != self.generation {
                    return ActionTask::none();
                }
                self.discussion.busy = false;
                self.discussion.confirmation = None;
                match outcome {
                    Outcome::Applied => {
                        if self.discussion.saving_composer {
                            self.discussion.composer = None;
                        }
                        // Discarding is a detour, wherever it started; the
                        // composer it leads back to is under the popover.
                        if self.discussion.discarding {
                            self.discussion.review_open = false;
                        }
                        self.notice = Some(if self.discussion.submitting {
                            self.discussion.summary = text_editor::Content::new();
                            self.discussion.event = ReviewEvent::Comment;
                            self.discussion.review_open = false;
                            "Review submitted to GitHub.".into()
                        } else {
                            self.discussion.applied_notice.into()
                        });
                    }
                    // A refused submission is reported where it was made; the
                    // pane's notice would sit underneath the open popover.
                    Outcome::Refused(message) if self.discussion.submitting => {
                        self.discussion.submit_error =
                            Some(format!("GitHub didn’t accept the review. {message}"))
                    }
                    // Out from under the popover, where its notice shows.
                    Outcome::Refused(message) => {
                        if self.discussion.discarding {
                            self.discussion.review_open = false;
                        }
                        self.notice = Some(message)
                    }
                    // Every review write is blocked until this is resolved,
                    // and its resolution lives in the pane's notice slot.
                    Outcome::Unknown(message) => {
                        self.discussion.review_open = false;
                        self.discussion.unknown = Some(message);
                    }
                }
                if self.target.as_ref().is_some_and(|target| {
                    self.api
                        .polling_ready(&target.repository.authority(), false)
                }) {
                    self.refreshing = true;
                    let load = self.start_load();
                    self.notice_survives_load = Some(self.load_generation);
                    return load;
                }
                self.refreshing = false;
            }
            Action::AcknowledgeUnknown if !self.discussion.busy => {
                self.discussion.unknown = None;
                self.discussion.composer = None;
                self.discussion.confirmation = None;
                return self.refresh();
            }
            Action::ToggleThread(id) => {
                if !self.discussion.expanded.remove(&id) {
                    self.discussion.expanded.insert(id);
                }
            }
            Action::CancelSubmit if !self.discussion.submitting || !self.discussion.busy => {
                self.discussion.confirmation = None;
                // Back on the control that asked, not nowhere.
                return iced::widget::operation::focus(self.question_ids.submit.clone());
            }
            Action::ToggleReview if !self.discussion.submitting || !self.discussion.busy => {
                self.discussion.review_open = !self.discussion.review_open;
                self.discussion.confirmation = None;
                self.discussion.discard_confirmation = None;
                self.discussion.discard_from_composer = false;
                self.discussion.submit_error = None;
            }
            Action::CloseReview if !self.discussion.submitting || !self.discussion.busy => {
                self.discussion.review_open = false;
                self.discussion.confirmation = None;
                // A question closed with its popover is not asked again the
                // next time the popover opens.
                self.discussion.discard_confirmation = None;
                self.discussion.discard_from_composer = false;
                self.discussion.submit_error = None;
            }
            Action::DismissReview(opener)
                if self.discussion.review_open
                    && (!self.discussion.submitting || !self.discussion.busy) =>
            {
                drop(self.update_discussion(Action::CloseReview));
                return crate::ui_controls::return_focus(opener);
            }
            Action::BeginFile(path) if self.drafting_file(&path) => {
                // The file's draft is already open: take the reader back to it.
                self.effects.push(Effect::RevealFileDiscussion);
            }
            // Drafting is local until it is saved, so a background refresh
            // must not swallow keystrokes. Only an in-flight write, whose
            // completion replaces the draft, holds them back.
            Action::Composer(action) if !self.discussion.busy => {
                if let Some(composer) = &mut self.discussion.composer {
                    composer.content.perform(action);
                }
            }
            Action::Preview if !self.discussion.busy => {
                if let Some(composer) = &mut self.discussion.composer {
                    composer.preview = !composer.preview;
                    if composer.preview {
                        composer.parse(self.syntax_theme);
                    } else {
                        composer.markdown = Arc::default();
                        composer.fences.close_comment_preview();
                    }
                }
            }
            Action::Summary(action) if !self.discussion.busy => {
                self.discussion.summary.perform(action)
            }
            // Discarding a draft sends nothing, so a refresh does not hold it.
            // A write whose outcome was lost does: the draft is what the
            // reader compares with GitHub.
            Action::Cancel if self.can_discard_draft() => self.discussion.composer = None,
            Action::OpenLink(raw) => {
                if let Ok(url) = Url::parse(&raw)
                    && matches!(url.scheme(), "https" | "http")
                {
                    self.effects.push(Effect::OpenUrl(url));
                }
            }
            Action::Reanchored {
                generation,
                composer_revision,
                context,
                result,
            } => {
                if generation != self.generation
                    || composer_revision != self.discussion.composer_revision
                    || self
                        .context
                        .as_ref()
                        .is_none_or(|current| !same_diff_authority(current, &context))
                {
                    return ActionTask::none();
                }
                match result {
                    Ok(anchor) => {
                        if let Some(composer) = &mut self.discussion.composer {
                            composer.destination = Destination::Line(anchor);
                            composer.authority.context = context;
                            composer.authority.merge_base =
                                self.range.as_ref().map(|range| range.merge_base.clone());
                            composer.range = self.range.clone();
                            self.cache_dirty = true;
                            self.discussion.drafts_saved = false;
                            self.notice = Some("Draft re-anchored to the current head. Check its line before posting.".into());
                        }
                    }
                    Err(error) => self.notice = Some(error),
                }
            }
            Action::CancelDiscard => {
                self.discussion.discard_confirmation = None;
                // Back on the control that asked, not nowhere.
                let opener = if std::mem::take(&mut self.discussion.discard_from_composer) {
                    self.discussion.review_open = false;
                    &self.question_ids.discard_in_composer
                } else {
                    &self.question_ids.discard_in_review
                };
                return iced::widget::operation::focus(opener.clone());
            }
            _ if !self.can_mutate_discussion() => return ActionTask::none(),
            Action::Begin(anchor) => {
                if self
                    .selected
                    .as_ref()
                    .is_none_or(|path| path.display() != anchor.path)
                {
                    return ActionTask::none();
                }
                let authority = self.authority().expect("loaded review authority");
                if let Some(composer) = &mut self.discussion.composer {
                    if matches!(composer.destination, Destination::Line(_))
                        && discussion::same_identity(
                            &composer.authority.context,
                            &authority.context,
                        )
                        .is_ok()
                    {
                        composer.destination = Destination::Line(anchor);
                        composer.authority = authority;
                        composer.range = self.range.clone();
                        self.cache_dirty = true;
                    } else {
                        self.notice = Some("Save or cancel the open comment first.".into());
                    }
                    return ActionTask::none();
                }
                self.discussion.composer = Some(Composer {
                    authority,
                    range: self.range.clone(),
                    destination: Destination::Line(anchor),
                    content: text_editor::Content::new(),
                    preview: false,
                    markdown: Arc::default(),
                    fences: crate::code_fence::Fences::default(),
                });
            }
            Action::BeginFile(path) => {
                if self
                    .selected
                    .as_ref()
                    .is_none_or(|selected| selected.as_path().to_str() != Some(path.as_str()))
                {
                    return ActionTask::none();
                }
                if self.discussion.composer.is_some() {
                    self.notice = Some("Save or cancel the open comment first.".into());
                    return ActionTask::none();
                }
                self.discussion.composer = Some(Composer {
                    authority: self.authority().expect("loaded review authority"),
                    range: self.range.clone(),
                    destination: Destination::File(path),
                    content: text_editor::Content::new(),
                    preview: false,
                    markdown: Arc::default(),
                    fences: crate::code_fence::Fences::default(),
                });
                // File discussions sit above the first diff row.
                self.effects.push(Effect::RevealFileDiscussion);
            }
            Action::Reply(id) => {
                if self.discussion.composer.is_some() {
                    self.notice = Some("Save or cancel the open comment first.".into());
                    return ActionTask::none();
                }
                self.discussion.expanded.insert(id.clone());
                self.discussion.composer = Some(Composer {
                    authority: self.authority().expect("loaded review authority"),
                    range: self.range.clone(),
                    destination: Destination::Reply(id),
                    content: text_editor::Content::new(),
                    preview: false,
                    markdown: Arc::default(),
                    fences: crate::code_fence::Fences::default(),
                });
            }
            Action::Edit(id) => {
                if self.discussion.composer.is_some() {
                    self.notice = Some("Save or cancel the open comment first.".into());
                    return ActionTask::none();
                }
                let Some(comment) = self.discussion.conversation.as_ref().and_then(|c| {
                    c.threads.iter().flat_map(|t| &t.comments).find(|c| {
                        c.id.as_ref() == Some(&id) && c.viewer_did_author && c.is_pending()
                    })
                }) else {
                    return ActionTask::none();
                };
                self.discussion.composer = Some(Composer {
                    authority: self.authority().expect("loaded review authority"),
                    range: self.range.clone(),
                    destination: Destination::Edit(id),
                    content: text_editor::Content::with_text(&comment.body),
                    preview: false,
                    markdown: Arc::default(),
                    fences: crate::code_fence::Fences::default(),
                });
            }
            Action::Composer(_) | Action::Preview | Action::Summary(_) | Action::Cancel => {}
            Action::Event(event) => {
                self.discussion.event = event;
                self.discussion.confirmation = None;
                self.discussion.submit_error = None;
            }
            Action::Save | Action::SaveNow => {
                let single = matches!(action, Action::SaveNow);
                let Some(composer) = &self.discussion.composer else {
                    return ActionTask::none();
                };
                if matches!(
                    &composer.destination,
                    Destination::Line(_) | Destination::File(_)
                ) && (self
                    .context
                    .as_ref()
                    .is_none_or(|current| current.head_oid != composer.authority.context.head_oid)
                    || composer
                        .range
                        .as_ref()
                        .zip(self.range.as_ref())
                        .is_none_or(|(old, new)| old.merge_base != new.merge_base))
                {
                    self.notice = Some("The draft's diff changed. Re-anchor it to the current head, or select its new line in the gutter.".into());
                    return ActionTask::none();
                }
                if !single
                    && !matches!(composer.destination, Destination::Edit(_))
                    && self.pending_on_old_head()
                {
                    self.notice = Some(discussion::OLD_HEAD_REVIEW.into());
                    return ActionTask::none();
                }
                let authority = composer.authority.clone();
                let body = composer.content.text();
                if body.trim().is_empty() {
                    return ActionTask::none();
                }
                let mutation = match &composer.destination {
                    Destination::Line(anchor) => Mutation::Comment {
                        anchor: anchor.clone(),
                        body,
                        single,
                    },
                    Destination::File(path) => Mutation::FileComment {
                        path: path.clone(),
                        body,
                        single,
                    },
                    Destination::Reply(thread) => Mutation::Reply {
                        thread: thread.clone(),
                        body,
                        add_to_review: !single,
                    },
                    Destination::Edit(comment) => Mutation::Edit {
                        comment: comment.clone(),
                        body,
                    },
                };
                return self.send_discussion(authority, mutation);
            }
            Action::PrepareDiscard => {
                if let Some(authority) = self.authority()
                    && let Some(pending) = &authority.context.pending
                {
                    self.discussion.discard_confirmation =
                        Some((authority.clone(), pending.id.clone()));
                    // The composer offers this too; its confirmation lives
                    // in the review popover, and Keep review leads back.
                    self.discussion.discard_from_composer = !self.discussion.review_open;
                    self.discussion.review_open = true;
                    return self.focus_question(Question::DiscardPendingReview);
                }
            }
            Action::ConfirmDiscard => {
                if let Some((authority, review_id)) = self.discussion.discard_confirmation.take() {
                    return self.send_discussion(authority, Mutation::Discard { review_id });
                }
            }
            Action::Reanchor => {
                let Some(composer) = &self.discussion.composer else {
                    return ActionTask::none();
                };
                if discussion::same_identity(
                    &composer.authority.context,
                    &self.context.clone().expect("loaded context"),
                )
                .is_err()
                {
                    self.notice = Some("The account or pull request changed. Restore that account before using this draft.".into());
                    return ActionTask::none();
                }
                let Some(authority) = self.authority() else {
                    return ActionTask::none();
                };
                if matches!(composer.destination, Destination::File(_)) {
                    let composer = self.discussion.composer.as_mut().unwrap();
                    composer.authority = authority;
                    composer.range = self.range.clone();
                    self.cache_dirty = true;
                    self.discussion.drafts_saved = false;
                    return ActionTask::none();
                }
                let Destination::Line(anchor) = &composer.destination else {
                    return ActionTask::none();
                };
                let (Some(old), Some(new)) = (composer.range.clone(), self.range.clone()) else {
                    return ActionTask::none();
                };
                let anchor = anchor.clone();
                let git = self.git.clone();
                let cancellation = self.cancellation.clone();
                let worktree = authority.target.worktree.clone();
                let composer_revision = self.discussion.composer_revision;
                let generation = self.generation;
                let context = authority.context;
                return ActionTask::perform(
                    async move {
                        let result = tokio::task::spawn_blocking(move || {
                            discussion::reanchor(
                                git.as_ref(),
                                &worktree,
                                &old,
                                &new,
                                &anchor,
                                &cancellation,
                            )
                        })
                        .await
                        .unwrap_or_else(|error| Err(error.to_string()));
                        super::Action::Discussion(Action::Reanchored {
                            generation,
                            composer_revision,
                            context,
                            result,
                        })
                    },
                    |action| action,
                );
            }
            Action::Delete(comment) => {
                if let Some(authority) = self.authority() {
                    return self.send_discussion(authority, Mutation::Delete { comment });
                }
            }
            Action::Resolve { thread, resolved } => {
                if let Some(authority) = self.authority() {
                    return self.send_discussion(authority, Mutation::Resolve { thread, resolved });
                }
            }
            Action::PrepareSubmit => {
                self.discussion.submit_error = None;
                if self.discussion.composer.is_some() {
                    self.notice = Some(
                        "Save or cancel the open comment before submitting your review.".into(),
                    );
                    return ActionTask::none();
                }
                if self.pending_on_old_head() {
                    self.discussion.submit_error = Some(
                        "This pending review is on an older commit. Discard it to review the current head."
                            .into(),
                    );
                    return ActionTask::none();
                }
                if self.discussion.event == ReviewEvent::Comment
                    && self.discussion.summary.text().trim().is_empty()
                    && self.pending_count() == 0
                {
                    self.discussion.submit_error = Some("Write a summary or add a pending comment before submitting a Comment review.".into());
                    return ActionTask::none();
                }
                if let Some(authority) = self.authority() {
                    let request = SubmitReviewRequest {
                        pull_request_id: authority.context.pull_request_id.clone(),
                        review_id: authority.context.pending.as_ref().map(|p| p.id.clone()),
                        commit_oid: authority.context.head_oid.clone(),
                        event: self.discussion.event,
                        body: self.discussion.summary.text(),
                    };
                    let empty = PullRequestConversation::default();
                    let conversation = self.discussion.conversation.as_deref().unwrap_or(&empty);
                    let comments = match discussion::pending_snapshot(
                        conversation,
                        authority.context.pending.as_ref(),
                    ) {
                        Ok(comments) => comments,
                        Err(Outcome::Refused(message) | Outcome::Unknown(message)) => {
                            self.notice = Some(message);
                            return ActionTask::none();
                        }
                        Err(Outcome::Applied) => unreachable!(),
                    };
                    self.discussion.confirmation = Some((authority, request, comments));
                    return self.focus_question(Question::SubmitReview);
                }
            }
            Action::ConfirmSubmit => {
                // The confirmation stays on screen, reading "Submitting…",
                // until the outcome arrives and clears it.
                if let Some((authority, request, comments)) = self.discussion.confirmation.clone() {
                    self.discussion.submit_error = None;
                    return self.send_discussion(authority, Mutation::Submit { request, comments });
                }
            }
            Action::AcknowledgeUnknown
            | Action::ToggleReview
            | Action::CloseReview
            | Action::DismissReview(_)
            | Action::CancelSubmit => {}
        }
        ActionTask::none()
    }

    /// GitHub accepts no new comment into a pending review of an older head.
    fn pending_on_old_head(&self) -> bool {
        self.context.as_ref().is_some_and(|context| {
            context.pending.as_ref().is_some_and(|pending| {
                pending.commit_oid.as_deref() != Some(context.head_oid.as_str())
            })
        })
    }

    fn pending_count(&self) -> u64 {
        self.context
            .as_ref()
            .and_then(|context| context.pending.as_ref())
            .map_or(0, |pending| pending.comment_count)
    }

    /// The pull request's review entry point. Submission is disclosed on
    /// demand: a quiet button until comments are pending, then a primary
    /// one that carries their count, like a forge's "Finish your review".
    pub fn review_control(&self, modal_open: bool) -> Element<'_, super::Action> {
        let pending = self.pending_count();
        let available = !modal_open && self.has_discussion_authority();
        let mut label: Vec<Element<'_, Action>> = vec![
            design::body(if pending == 0 {
                "Review"
            } else {
                "Finish review"
            })
            .wrapping(iced::widget::text::Wrapping::None)
            .into(),
        ];
        if pending > 0 {
            label.push(crate::ui_controls::count_badge(
                pending.to_string(),
                crate::ui_controls::CountTone::OnAccent,
            ));
        }
        let button = button::custom(
            widget::row::with_children(label)
                .spacing(6)
                .align_y(Alignment::Center),
        )
        .class(if pending > 0 {
            cosmic::theme::Button::Suggested
        } else {
            cosmic::theme::Button::Standard
        })
        .padding([3, 10])
        .id(self.question_ids.review.clone())
        .selected(self.discussion.review_open)
        .on_press_maybe(available.then_some(Action::ToggleReview));
        let tip = if !self.has_discussion_authority() {
            "Reviewing needs this pull request loaded from GitHub"
        } else if pending == 0 {
            "Approve, request changes, or comment on the pull request"
        } else {
            "Submit your pending comments as a review"
        };
        let anchor = crate::interaction::tooltip(button, tip);
        let popup = (self.discussion.review_open && !modal_open).then(|| self.review_popup());
        let element = crate::ui_controls::popover(
            anchor,
            popup,
            widget::popover::Position::Point(iced::Point::new(0.0, REVIEW_POPUP_OFFSET)),
            self.review_close(),
        );
        element.map(|action| self.review_action(action))
    }

    fn review_popup(&self) -> Element<'_, Action> {
        let enabled = self.can_mutate_discussion();
        let pending = self.pending_count();
        let mut rows: Vec<Element<'_, Action>> = Vec::new();
        if let Some((authority, _)) = &self.discussion.discard_confirmation {
            rows.push(design::heading("Discard pending review?").into());
            rows.push(design::body(format!("This deletes the pending review and {} from GitHub. Your local composer is kept.", match authority.context.pending.as_ref().map_or(0, |pending| pending.comment_count) { 1 => "its draft comment".to_owned(), count => format!("all {count} draft comments") })).into());
            rows.push(popup_actions(
                crate::ui_controls::button::secondary("Keep review")
                    .id(self.question_ids.dismiss.clone())
                    .on_press(Action::CancelDiscard),
                crate::ui_controls::button::destructive("Discard review")
                    .id(self.question_ids.confirm.clone())
                    .on_press_maybe(enabled.then_some(Action::ConfirmDiscard)),
            ));
        } else if let Some((authority, request, _)) = &self.discussion.confirmation {
            let comments = match authority
                .context
                .pending
                .as_ref()
                .map_or(0, |p| p.comment_count)
            {
                0 => "no pending comments".to_owned(),
                1 => "1 pending comment".to_owned(),
                count => format!("{count} pending comments"),
            };
            rows.push(design::heading(format!("{}?", request.event.label())).into());
            rows.push(
                design::body(format!(
                    "Submits to {}/{} #{} at commit {} with {comments}.",
                    authority.target.repository.owner,
                    authority.target.repository.name,
                    authority.target.pull_request.number,
                    request.commit_oid.get(..7).unwrap_or(&request.commit_oid),
                ))
                .wrapping(iced::widget::text::Wrapping::Word)
                .into(),
            );
            if !request.body.trim().is_empty() {
                rows.push(
                    widget::container(
                        design::body(request.body.as_str())
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
                    )
                    .padding([space::S, space::M])
                    .width(Length::Fill)
                    .max_height(160)
                    .class(cosmic::theme::Container::custom(|theme| {
                        widget::container::Style {
                            background: Some(iced::Background::Color(design::sunken(theme))),
                            border: iced::Border {
                                radius: design::RADIUS_XS.into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        }
                    }))
                    .into(),
                );
            }
            rows.push(popup_actions(
                crate::ui_controls::button::secondary("Back")
                    .id(self.question_ids.dismiss.clone())
                    .on_press_maybe((!self.discussion.busy).then_some(Action::CancelSubmit)),
                crate::ui_controls::button::primary("Submit review")
                    .instead("Submitting…", self.discussion.busy)
                    .id(self.question_ids.confirm.clone())
                    .on_press_maybe(enabled.then_some(Action::ConfirmSubmit)),
            ));
        } else {
            rows.push(design::heading("Finish your review").into());
            let old_head = self.pending_on_old_head();
            if let Some(pending) = self
                .context
                .as_ref()
                .and_then(|context| context.pending.as_ref())
            {
                let commit = pending.commit_oid.as_deref().unwrap_or("unknown");
                rows.push(design::body(format!("You have a pending review with {} on {}.{}", comment_count(pending.comment_count), commit.get(..7).unwrap_or(commit), if old_head { " This review belongs to an old head. Discard it to start a review on the current head." } else { "" })).into());
                rows.push(
                    crate::ui_controls::button::secondary("Discard pending review…")
                        .id(self.question_ids.discard_in_review.clone())
                        .on_press_maybe(enabled.then_some(Action::PrepareDiscard))
                        .into(),
                );
            }
            // Its comments can't be published to this head, so promising
            // them would contradict the explanation above.
            if !old_head {
                rows.push(
                design::caption(match pending {
                    0 => "No pending comments. Comment on a line from the diff gutter, or on a whole file from its toolbar.".to_owned(),
                    1 => "1 pending comment will be published with this review.".to_owned(),
                    count => format!("{count} pending comments will be published with this review."),
                })
                .wrapping(iced::widget::text::Wrapping::Word)
                .into(),
            );
            }
            let own = self.context.as_ref().is_some_and(|c| c.viewer_is_author);
            let drafting = self.discussion.composer.is_some();
            let empty_comment = self.discussion.event == ReviewEvent::Comment
                && self.discussion.summary.text().trim().is_empty()
                && pending == 0;
            // None of these can be used until the old review is discarded,
            // which leaves Discard as the way forward.
            if !old_head {
                if own {
                    rows.push(design::caption("GitHub allows comments on your own pull request, but not approval or requests for changes.").into());
                }
                let mut editor = text_editor::TextEditor::new(&self.discussion.summary)
                    .placeholder("Leave a comment on the pull request (optional)")
                    .padding(space::M)
                    .height(96);
                if !self.discussion.busy {
                    editor = editor.on_action(Action::Summary);
                }
                rows.push(editor.into());
                let mut choices: Vec<Element<'_, Action>> = [
                    (
                        ReviewEvent::Comment,
                        "Submit general feedback without explicit approval.",
                    ),
                    (
                        ReviewEvent::Approve,
                        "Give your approval to merge these changes.",
                    ),
                    (
                        ReviewEvent::RequestChanges,
                        "Submit feedback that must be addressed before merging.",
                    ),
                ]
                .into_iter()
                .map(|(event, description)| {
                    event_choice(
                        event,
                        description,
                        event == self.discussion.event,
                        enabled && (!own || event == ReviewEvent::Comment),
                    )
                })
                .collect();
                if own {
                    choices.push(
                        design::caption(
                            "You can’t approve or request changes on your own pull request.",
                        )
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .into(),
                    );
                }
                rows.push(
                    widget::column::with_children(choices)
                        .spacing(space::XXS)
                        .into(),
                );
                if drafting {
                    if let Some(composer) = &self.discussion.composer {
                        let mut editor =
                            text_editor::TextEditor::new(&composer.content).height(100);
                        if !self.discussion.busy {
                            editor = editor.on_action(Action::Composer);
                        }
                        rows.push(editor.into());
                        rows.push(
                            crate::ui_controls::button::quiet("Discard local comment")
                                .on_press_maybe(self.can_discard_draft().then_some(Action::Cancel))
                                .into(),
                        );
                    }
                    rows.push(
                        design::caption(
                            "Save or cancel the comment you’re writing before submitting.",
                        )
                        .class(cosmic::theme::Text::Custom(design::warning_text))
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .into(),
                    );
                }
                if empty_comment {
                    rows.push(
                        design::caption(
                            "Write a summary or add a pending comment to submit a Comment review.",
                        )
                        .into(),
                    );
                }
            }
            rows.push(popup_actions(
                crate::ui_controls::button::secondary("Cancel")
                    .on_press(self.review_close().dismiss()),
                crate::interaction::tooltip(
                    crate::ui_controls::button::primary("Submit review")
                        .instead("Saving…", self.discussion.busy)
                        .id(self.question_ids.submit.clone())
                        .on_press_maybe(
                            (enabled && !drafting && !empty_comment && !old_head)
                                .then_some(Action::PrepareSubmit),
                        ),
                    if old_head {
                        "Discard the pending review on the older commit before submitting."
                    } else if empty_comment {
                        "Write a summary or add a pending comment to submit a Comment review."
                    } else {
                        "Confirm and submit this review"
                    },
                ),
            ));
        }
        if let Some(error) = &self.discussion.submit_error {
            // Just above the actions, where the eye returns after submitting.
            rows.insert(
                rows.len() - 1,
                design::caption(error.as_str())
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .into(),
            );
        }
        let rows = widget::column::with_children(rows).spacing(space::M);
        let rows = match self.review_question() {
            Some(question) => crate::question::inline_question(question, rows),
            None => rows.into(),
        };
        widget::container(rows)
            .padding(space::S)
            .width(Length::Fixed(REVIEW_POPUP_WIDTH))
            .into()
    }

    /// The review popover's content, as the pane's actions.
    #[cfg(any(test, feature = "test-support"))]
    pub fn review_popup_for_test(&self) -> Element<'_, super::Action> {
        self.review_popup().map(|action| self.review_action(action))
    }

    /// The question the review popover asks, while it is open.
    pub fn review_question(&self) -> Option<Question> {
        if !self.discussion.review_open {
            None
        } else if self.discussion.discard_confirmation.is_some() {
            Some(Question::DiscardPendingReview)
        } else if self.discussion.confirmation.is_some() {
            Some(Question::SubmitReview)
        } else {
            None
        }
    }

    /// How the review popover closes. Escape answers its question with the
    /// question's dismissal, and otherwise closes it, back on the control
    /// that opened it.
    fn review_close(&self) -> crate::ui_controls::Close<Action> {
        let question = self.review_question();
        crate::ui_controls::Close::new(
            Action::CloseReview,
            self.question_ids.review.clone(),
            |opener| match question {
                Some(Question::DiscardPendingReview) => Action::CancelDiscard,
                Some(_) => Action::CancelSubmit,
                None => Action::DismissReview(opener),
            },
        )
    }

    /// What Escape does to the open review popover, as its surface answers
    /// it: see [`Self::review_close`].
    pub fn review_escape(&self) -> Option<super::Action> {
        self.discussion
            .review_open
            .then(|| self.review_action(self.review_close().dismiss()))
    }

    /// The control that opens the review popover, where Escape returns.
    #[cfg(any(test, feature = "test-support"))]
    pub fn review_control_id(&self) -> widget::Id {
        self.question_ids.review.clone()
    }

    /// The controls that ask the review popover's questions: Discard pending
    /// review and Submit review.
    #[cfg(any(test, feature = "test-support"))]
    pub fn review_opener_ids(&self) -> (widget::Id, widget::Id) {
        (
            self.question_ids.discard_in_review.clone(),
            self.question_ids.submit.clone(),
        )
    }

    /// The review popover's question's dismissal and committing action.
    #[cfg(any(test, feature = "test-support"))]
    pub fn review_question_ids(&self) -> (widget::Id, widget::Id) {
        (
            self.question_ids.dismiss.clone(),
            self.question_ids.confirm.clone(),
        )
    }

    /// Moves the keyboard to where `question` opens.
    fn focus_question(&self, question: Question) -> ActionTask {
        question.focus_task(
            self.question_ids.dismiss.clone(),
            self.question_ids.confirm.clone(),
        )
    }

    /// Starts a discussion on the selected file as a whole. Line comments
    /// begin in the diff gutter; this is the file header's counterpart.
    ///
    /// `diff_can_show` says whether the diff beside it can render a file
    /// discussion. Where it cannot, a new draft would be invisible yet hold
    /// every other comment and the submission, so the control is withheld;
    /// an existing draft keeps its control so it is never lost track of.
    pub fn file_comment_control(
        &self,
        modal_open: bool,
        diff_can_show: bool,
    ) -> Option<Element<'_, super::Action>> {
        let path = self.selected.as_ref()?.as_path().to_str()?.to_owned();
        let drafting_here = self.drafting_file(&path);
        if !diff_can_show && !drafting_here {
            return None;
        }
        let enabled = self.file_comment_enabled(&path, modal_open);
        let control: Element<'_, Action> = crate::ui_controls::icon_button(
            Icon::Comment,
            if drafting_here {
                "Show the comment on this file"
            } else if self.has_discussion_authority() {
                "Comment on this file"
            } else {
                "Comment on this file · Read only until GitHub refreshes"
            },
        )
        .selected(drafting_here)
        .on_press_maybe(enabled.then_some(Action::BeginFile(path)))
        .into();
        Some(control.map(|action| self.review_action(action)))
    }

    /// While a file's draft is open its comment control stays live and leads
    /// back to it, even in a read-only cached review, since revealing it posts
    /// nothing; any other open draft must be finished first.
    fn file_comment_enabled(&self, path: &str, modal_open: bool) -> bool {
        !modal_open
            && (self.drafting_file(path)
                || (self.can_mutate_discussion() && self.discussion.composer.is_none()))
    }

    fn drafting_file(&self, path: &str) -> bool {
        self.discussion.composer.as_ref().is_some_and(
            |composer| matches!(&composer.destination, Destination::File(file) if file == path),
        )
    }

    /// A write whose outcome was lost blocks every other review write until
    /// the reader has compared the draft with GitHub, so it is shown with the
    /// pane's notices rather than inside a surface that may be closed.
    pub(super) fn discussion_notice(&self, modal_open: bool) -> Option<Element<'_, super::Action>> {
        let message = self.discussion.unknown.as_ref()?;
        let element: Element<'_, Action> = widget::column::with_children(vec![
            design::caption(format!(
                "GitHub may have received the last review change. Check the discussion before continuing. {message}"
            ))
            .class(cosmic::theme::Text::Custom(design::warning_text))
            .wrapping(iced::widget::text::Wrapping::Word)
            .width(Length::Fill)
            .into(),
            crate::ui_controls::button::quiet("I checked GitHub; continue")
                .on_press_maybe(
                    (!modal_open && !self.discussion.busy).then_some(Action::AcknowledgeUnknown),
                )
                .into(),
        ])
        .spacing(space::XS)
        .padding(Padding::from([space::XS, space::M]))
        .into();
        Some(element.map(|action| self.review_action(action)))
    }
}

/// Why a cached review's thread controls are disabled, in the words of its
/// "read only until GitHub refreshes" notice.
const READ_ONLY_UNTIL_REFRESH: &str = "Read only until GitHub refreshes";
/// Where the submission popover opens, below its anchor button.
const REVIEW_POPUP_OFFSET: f32 = 30.0;
const REVIEW_POPUP_WIDTH: f32 = 380.0;

fn comment_count(count: u64) -> String {
    match count {
        1 => "1 comment".into(),
        count => format!("{count} comments"),
    }
}

/// One review verdict: a radio mark, its name, and what it tells the author.
fn event_choice<'a>(
    event: ReviewEvent,
    description: &'a str,
    selected: bool,
    enabled: bool,
) -> Element<'a, Action> {
    let mark = widget::container(
        widget::container(widget::Space::new())
            .width(6)
            .height(6)
            .class(cosmic::theme::Container::custom(move |theme| {
                widget::container::Style {
                    background: selected
                        .then(|| iced::Background::Color(design::accent_color(theme))),
                    border: iced::Border {
                        radius: 3.0.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            })),
    )
    .center(Length::Fixed(14.0))
    .class(cosmic::theme::Container::custom(move |theme| {
        widget::container::Style {
            border: iced::Border {
                color: if selected {
                    design::accent_color(theme)
                } else {
                    design::muted_icon_color(theme)
                },
                width: 1.5,
                radius: 7.0.into(),
            },
            ..Default::default()
        }
    }));
    let mut title = design::body(event.label());
    let mut detail = design::caption(description).wrapping(iced::widget::text::Wrapping::Word);
    if !enabled {
        title = title.class(cosmic::theme::Text::Custom(unavailable_text));
        detail = detail.class(cosmic::theme::Text::Custom(unavailable_text));
    }
    let content = widget::row::with_children(vec![
        widget::container(mark)
            .padding(Padding {
                top: space::XXS,
                ..Padding::ZERO
            })
            .into(),
        widget::column::with_children(vec![title.into(), detail.into()])
            .spacing(1)
            .width(Length::Fill)
            .into(),
    ])
    .spacing(10)
    .align_y(Alignment::Start);
    if !enabled {
        // An unavailable verdict is plain, dimmed text rather than a
        // disabled button, whose own palette would override the dimming.
        return widget::container(content)
            .padding([5.0, space::S])
            .width(Length::Fill)
            .into();
    }
    button::custom(content)
        .class(crate::ui_controls::control_style(false, None))
        .padding([5.0, space::S])
        .width(Length::Fill)
        .on_press(Action::Event(event))
        .into()
}

fn unavailable_text(theme: &cosmic::Theme) -> iced::widget::text::Style {
    let mut color = design::muted_color(theme);
    color.a *= 0.55;
    iced::widget::text::Style {
        color: Some(color),
        ..Default::default()
    }
}

/// A popover's dismissive and committing actions, the commit at the trailing
/// edge where the eye finishes reading.
fn popup_actions<'a>(
    dismiss: impl Into<Element<'a, Action>>,
    commit: impl Into<Element<'a, Action>>,
) -> Element<'a, Action> {
    widget::row::with_children(vec![
        widget::Space::new().width(Length::Fill).into(),
        dismiss.into(),
        commit.into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center)
    .into()
}

impl State {
    pub fn review_action(&self, action: Action) -> super::Action {
        super::Action::Discussion(Action::Fenced {
            generation: self.generation,
            authority_revision: self.authority_revision,
            action: Box::new(action),
        })
    }

    pub(super) fn discussion_counts(&self, path: &str) -> (usize, usize) {
        self.discussion
            .threads
            .get(path)
            .map_or((0, 0), |file| (file.comments, file.unresolved))
    }

    pub fn annotation_revision(&self) -> (u64, u64) {
        (self.generation, self.discussion.revision)
    }

    fn composer_on(&self, path: &str, old: Option<u32>, new: Option<u32>, leading: bool) -> bool {
        self.composer_at(path, old, new, leading, None)
    }

    fn composer_stale(&self, composer: &Composer) -> bool {
        self.context.as_ref().is_some_and(|context| {
            context.head_oid != composer.authority.context.head_oid
                || composer
                    .range
                    .as_ref()
                    .zip(self.range.as_ref())
                    .is_none_or(|(a, b)| a.merge_base != b.merge_base)
        })
    }

    fn composer_at(
        &self,
        path: &str,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
        bounds: Option<[usize; 2]>,
    ) -> bool {
        let Some(composer) = &self.discussion.composer else {
            return false;
        };
        match &composer.destination {
            Destination::Line(anchor) => {
                if self.composer_stale(composer) {
                    return leading;
                }
                !leading
                    && anchor.path == path
                    && match anchor.side {
                        crate::github::ReviewDiffSide::Left => {
                            old.map(u64::from) == Some(anchor.line)
                        }
                        crate::github::ReviewDiffSide::Right => {
                            new.map(u64::from) == Some(anchor.line)
                        }
                    }
            }
            Destination::File(file) => leading && (file == path || self.composer_stale(composer)),
            Destination::Reply(id) => self
                .threads_at(path, old, new, leading, bounds)
                .any(|t| &t.id == id),
            Destination::Edit(id) => self
                .threads_at(path, old, new, leading, bounds)
                .any(|t| t.comments.iter().any(|c| c.id.as_ref() == Some(id))),
        }
    }

    fn threads_on<'a>(
        &'a self,
        path: &'a str,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
    ) -> impl Iterator<Item = &'a PullRequestReviewThread> {
        self.threads_at(path, old, new, leading, None)
    }

    fn threads_at<'a>(
        &'a self,
        path: &'a str,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
        bounds: Option<[usize; 2]>,
    ) -> impl Iterator<Item = &'a PullRequestReviewThread> {
        use crate::github::ReviewDiffSide::{Left, Right};
        let file = self.discussion.threads.get(path);
        let top = file
            .filter(|_| leading)
            .map(|file| file.leading.as_slice())
            .unwrap_or_default();
        let left = file
            .filter(|_| !leading)
            .and_then(|file| file.lines.get(&(Left, u64::from(old?))));
        let right = file
            .filter(|_| !leading)
            .and_then(|file| file.lines.get(&(Right, u64::from(new?))));
        top.iter()
            .chain(
                file.into_iter()
                    .filter(move |_| leading && bounds.is_some())
                    .flat_map(move |file| {
                        file.anchored.iter().filter(move |index| {
                            let Some(thread) = self
                                .discussion
                                .conversation
                                .as_ref()
                                .and_then(|conversation| conversation.threads.get(**index))
                            else {
                                return false;
                            };
                            let counts = bounds.unwrap_or_default();
                            let count = counts[usize::from(thread.side == Right)];
                            thread
                                .line
                                .is_some_and(|line| line == 0 || line > count as u64)
                        })
                    }),
            )
            .chain(left.into_iter().flatten())
            .chain(right.into_iter().flatten())
            .filter_map(|index| self.discussion.conversation.as_ref()?.threads.get(*index))
    }

    pub fn has_annotation(
        &self,
        path: &str,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
    ) -> bool {
        self.threads_on(path, old, new, leading).next().is_some()
            || self.composer_on(path, old, new, leading)
    }

    /// How many discussions, counting an open composer, are anchored to a
    /// line in `old` or `new`, so a diff that folds those lines away can say
    /// what it is hiding. Costs one pass over the file's anchored lines.
    pub fn discussions_within(
        &self,
        path: &str,
        old: std::ops::RangeInclusive<u32>,
        new: std::ops::RangeInclusive<u32>,
    ) -> usize {
        use crate::github::ReviewDiffSide::{Left, Right};
        let within = |side, line: u64| {
            let range = match side {
                Left => &old,
                Right => &new,
            };
            u32::try_from(line).is_ok_and(|line| range.contains(&line))
        };
        let threads = self.discussion.threads.get(path).map_or(0, |file| {
            file.lines
                .iter()
                .filter(|((side, line), _)| within(*side, *line))
                .map(|(_, threads)| threads.len())
                .sum()
        });
        let composer = self.discussion.composer.as_ref().is_some_and(|composer| {
            matches!(&composer.destination, Destination::Line(anchor)
                if anchor.path == path && within(anchor.side, anchor.line))
        });
        threads + usize::from(composer)
    }

    /// Natural-height content; the diff measures this before reserving space.
    pub fn annotation<'a>(
        &'a self,
        path: &'a str,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
    ) -> Element<'a, super::Action> {
        self.annotation_at(path, old, new, leading, None)
    }

    pub fn has_leading_annotation(&self, path: &str, bounds: [usize; 2]) -> bool {
        self.threads_at(path, None, None, true, Some(bounds))
            .next()
            .is_some()
            || self.composer_at(path, None, None, true, Some(bounds))
    }

    pub fn leading_annotation<'a>(
        &'a self,
        path: &'a str,
        bounds: [usize; 2],
    ) -> Element<'a, super::Action> {
        self.annotation_at(path, None, None, true, Some(bounds))
    }

    fn annotation_at<'a>(
        &'a self,
        path: &'a str,
        old: Option<u32>,
        new: Option<u32>,
        leading: bool,
        bounds: Option<[usize; 2]>,
    ) -> Element<'a, super::Action> {
        let enabled = self.can_mutate_discussion();
        let mut rows: Vec<Element<'a, Action>> = Vec::new();
        for thread in self.threads_at(path, old, new, leading, bounds) {
            let expanded = !thread.resolved || self.discussion.expanded.contains(&thread.id);
            let mut label = format!(
                "{}{} · {}",
                if thread.outdated { "Outdated · " } else { "" },
                if thread.resolved {
                    "Resolved"
                } else {
                    "Discussion"
                },
                comment_count(thread.comments.len() as u64)
            );
            if leading && !thread.outdated {
                label = match thread.line {
                    Some(line) => format!("Line {line} · unavailable in this diff · {label}"),
                    // GitHub reports no line, current or original, only for
                    // a discussion of the file as a whole.
                    None => format!("Whole file · {label}"),
                };
            }
            rows.push(
                crate::ui_controls::button::quiet(label)
                    .on_press(Action::ToggleThread(thread.id.clone()))
                    .into(),
            );
            if !expanded {
                continue;
            }
            for comment in &thread.comments {
                let body = if let Some(items) = comment
                    .id
                    .as_ref()
                    .and_then(|id| self.discussion.markdown.get(id))
                {
                    let theme = cosmic::theme::active();
                    crate::code_fence::view(
                        items,
                        design::markdown_settings(&theme, design::TEXT_BODY),
                        &self.discussion.fences,
                    )
                    .map(|uri| Action::OpenLink(uri.to_string()))
                } else {
                    design::body(&comment.body).into()
                };
                let mut actions: Vec<Element<'a, Action>> = Vec::with_capacity(3);
                if comment.is_pending() {
                    actions.push(design::caption("Pending").into());
                }
                if comment.viewer_did_author
                    && comment.is_pending()
                    && let Some(id) = &comment.id
                {
                    // Waiting doesn't help where GitHub refuses, so that
                    // reason comes first.
                    let blocker = self.discussion_write_blocker();
                    let control = |icon: Icon,
                                   name: &'static str,
                                   allowed: bool,
                                   refusal: &'static str,
                                   action: Action|
                     -> Element<'a, Action> {
                        let control = crate::ui_controls::icon_button(icon, name)
                            .compact()
                            .on_press_maybe((enabled && allowed).then_some(action));
                        match (!allowed).then_some(refusal).or(blocker) {
                            Some(reason) => control.disabled_reason(reason),
                            None => control,
                        }
                        .into()
                    };
                    actions.push(control(
                        Icon::Edit,
                        "Edit draft comment",
                        comment.viewer_can_update,
                        "GitHub doesn't allow you to edit this comment",
                        Action::Edit(id.clone()),
                    ));
                    actions.push(control(
                        Icon::Delete,
                        "Delete draft comment",
                        comment.viewer_can_delete,
                        "GitHub doesn't allow you to delete this comment",
                        Action::Delete(id.clone()),
                    ));
                }
                rows.push(crate::ui_controls::comment_card(
                    comment
                        .author
                        .as_ref()
                        .map_or("Deleted account", |author| author.login.as_str()),
                    &comment.created_at,
                    body,
                    // Apart enough that Delete, which reaches GitHub at
                    // once, isn't pressed for Edit.
                    widget::row::with_children(actions)
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .into(),
                ));
            }
            let can_resolve = if thread.resolved {
                thread.viewer_can_unresolve
            } else {
                thread.viewer_can_resolve
            };
            rows.push(
                widget::row::with_children(vec![
                    self.read_only_reason(
                        crate::ui_controls::button::quiet("Reply")
                            .on_press_maybe(enabled.then_some(Action::Reply(thread.id.clone()))),
                    ),
                    self.read_only_reason(
                        crate::ui_controls::button::quiet("Resolve")
                            .instead("Reopen", thread.resolved)
                            .on_press_maybe((enabled && can_resolve).then_some(Action::Resolve {
                                thread: thread.id.clone(),
                                resolved: !thread.resolved,
                            })),
                    ),
                ])
                .spacing(space::S)
                .into(),
            );
            if thread.truncated {
                rows.push(design::caption("More comments are available on GitHub.").into());
            }
        }
        let has_pending_review = self
            .context
            .as_ref()
            .is_some_and(|context| context.pending.is_some());
        let pending_on_old_head = self.pending_on_old_head();
        if self.composer_at(path, old, new, leading, bounds)
            && let Some(composer) = &self.discussion.composer
        {
            let label = match &composer.destination {
                Destination::Line(anchor) if anchor.start_line != anchor.line => {
                    format!("New comment · lines {}–{}", anchor.start_line, anchor.line)
                }
                Destination::Line(anchor) => format!("New comment · line {}", anchor.line),
                Destination::File(_) => "New comment · whole file".into(),
                Destination::Reply(_) => "Reply".into(),
                Destination::Edit(_) => "Edit pending comment".into(),
            };
            rows.push(design::heading(label).into());
            let stale = matches!(
                composer.destination,
                Destination::Line(_) | Destination::File(_)
            ) && self.context.as_ref().is_some_and(|context| {
                context.head_oid != composer.authority.context.head_oid
                    || composer
                        .range
                        .as_ref()
                        .zip(self.range.as_ref())
                        .is_none_or(|(a, b)| a.merge_base != b.merge_base)
            });
            if stale {
                rows.push(design::caption("The draft is kept, but its diff changed. Re-anchor it automatically, or pick a new line in the gutter.").into());
                rows.push(
                    crate::ui_controls::button::secondary("Re-anchor to current head")
                        .on_press_maybe(enabled.then_some(Action::Reanchor))
                        .into(),
                );
            }
            if composer.preview {
                rows.push(
                    crate::code_fence::view(
                        &composer.markdown,
                        crate::design::markdown_settings(
                            &cosmic::theme::active(),
                            crate::design::TEXT_BODY,
                        ),
                        &composer.fences,
                    )
                    .map(|uri| Action::OpenLink(uri.to_string())),
                );
            } else {
                let mut editor = text_editor::TextEditor::new(&composer.content)
                    .placeholder("Leave a review comment…")
                    .height(140);
                if !self.discussion.busy {
                    editor = editor.on_action(Action::Composer);
                }
                rows.push(editor.into());
            }
            let editing = matches!(composer.destination, Destination::Edit(_));
            if pending_on_old_head && !editing {
                rows.push(
                    design::caption("Your pending review is on an older commit, so this can't be added to it. Discard that review to start one on this head, or comment now.")
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .into(),
                );
                rows.push(
                    crate::ui_controls::button::secondary("Discard pending review…")
                        .id(self.question_ids.discard_in_composer.clone())
                        .on_press_maybe(enabled.then_some(Action::PrepareDiscard))
                        .into(),
                );
            }
            rows.push(
                widget::row::with_children(vec![
                    // Starting a review relabels this button; the
                    // controls beside it stay put.
                    self.read_only_reason(
                        crate::ui_controls::button::primary("Comment")
                            .instead(
                                "Save comment",
                                matches!(composer.destination, Destination::Edit(_)),
                            )
                            .instead("Add to review", has_pending_review)
                            .on_press_maybe(
                                (enabled
                                    && !stale
                                    && (editing || !pending_on_old_head)
                                    && !composer.content.text().trim().is_empty())
                                .then_some(
                                    if matches!(composer.destination, Destination::Edit(_))
                                        || has_pending_review
                                    {
                                        Action::Save
                                    } else {
                                        Action::SaveNow
                                    },
                                ),
                            ),
                    ),
                    self.read_only_reason(
                        crate::ui_controls::button::secondary("Add to review")
                            .instead("Comment now", has_pending_review)
                            .on_press_maybe(
                                (enabled
                                    && !stale
                                    && !matches!(composer.destination, Destination::Edit(_))
                                    && !composer.content.text().trim().is_empty())
                                .then_some(if has_pending_review {
                                    Action::SaveNow
                                } else {
                                    Action::Save
                                }),
                            ),
                    ),
                    // Local to the draft, so live through a background
                    // refresh, as typing is; only a write in flight holds them.
                    crate::ui_controls::button::quiet("Preview")
                        .instead("Write", composer.preview)
                        .on_press_maybe((!self.discussion.busy).then_some(Action::Preview))
                        .into(),
                    crate::ui_controls::button::secondary("Cancel")
                        .on_press_maybe(self.can_discard_draft().then_some(Action::Cancel))
                        .into(),
                ])
                .spacing(space::S)
                .into(),
            );
        }
        let element: Element<'_, Action> =
            widget::container(widget::column::with_children(rows).spacing(space::S))
                .padding(space::M)
                .width(Length::Fill)
                .into();
        element.map(|action| self.review_action(action))
    }
}

/// Fixtures the application's tests share with this module's.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use super::*;
    use crate::pull_request_review::test_support::{entry, loaded, target};

    pub fn ready() -> State {
        let mut state = State::new(
            Arc::new(ScriptedApi::new()),
            RepositoryService::system("git"),
        );
        state.target = Some(target(1));
        state.adopt(&loaded(
            vec![entry("file.rs", ChangeKind::Modified)],
            vec![],
        ));
        state.selected = Some(RepoPath::parse("file.rs").unwrap());
        state
    }

    /// A review that has opened with no file chosen yet, as one does when
    /// it is picked from the list.
    pub fn ready_unselected() -> State {
        let mut state = ready();
        state.selected = None;
        state
    }

    pub fn with_old_head_review(state: &mut State) {
        let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
        next.context.pending = Some(crate::github::PendingReview {
            id: "REVIEW_old".into(),
            comment_count: 1,
            commit_oid: Some("0".repeat(40)),
        });
        state.adopt(&next);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::test_support::*;
    use super::*;
    use crate::github::ReviewDiffSide;
    use crate::pull_request_review::test_support::{entry, loaded, target};

    #[tokio::test]
    async fn discussion_load_reports_the_redacted_github_error_detail() {
        use crate::process::ProcessOutput;
        use cosmic::iced::futures::StreamExt;

        let failure = ProcessOutput {
            exit_code: Some(1),
            signal: None,
            success: false,
            stdout: vec![],
            stderr: b"gh: Could not resolve host: api.github.com (gho_fixturecredential)\nextra detail\n"
                .to_vec(),
        }
        .require_success(Path::new("gh"))
        .unwrap_err();
        let api = ScriptedApi::new();
        *api.conversation_error.lock().unwrap() = Some(failure.into());
        let mut state = ready();
        state.api = Arc::new(api);
        let mut stream = iced::runtime::task::into_stream(state.load_discussion()).unwrap();
        let Some(iced::runtime::Action::Output(action)) = stream.next().await else {
            panic!("discussion load must produce an action");
        };
        drop(state.update_inner(action));

        assert_eq!(
            state.notice.as_deref(),
            Some(
                "Could not load review discussion. gh: Could not resolve host: api.github.com ([redacted])"
            ),
        );
    }

    fn anchor() -> Anchor {
        Anchor {
            path: "file.rs".into(),
            side: ReviewDiffSide::Right,
            start_line: 4,
            line: 7,
        }
    }

    #[test]
    fn offline_cached_review_rejects_comment_actions_until_authority_refreshes() {
        use crate::pull_request_review::Action as ReviewAction;

        let (mut state, _) = crate::pull_request_review::test_support::state();
        drop(state.update(ReviewAction::Open(target(1))));
        state.cache_loading = true;
        drop(state.update(ReviewAction::Cached {
            generation: state.generation,
            result: Ok(Some(Arc::new(cache::fixture()))),
        }));
        drop(state.update(ReviewAction::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Err("Offline".into()),
        }));
        let path = RepoPath::parse("src/main.rs").unwrap();
        drop(state.update(ReviewAction::SelectFile(path.clone())));
        assert_eq!(state.load, LoadState::Ready);
        assert_eq!(state.selected(), Some(&path));
        assert!(state.context.is_none());

        let anchor = Anchor {
            path: "src/main.rs".into(),
            ..anchor()
        };
        for action in [
            Action::Begin(anchor.clone()),
            Action::BeginFile("src/main.rs".into()),
            Action::Reply("thread".into()),
        ] {
            // Use the same fencing and update dispatch as the diff gutter.
            let action = state.review_action(action);
            drop(state.update(action));
            assert!(state.discussion.composer.is_none());
            assert!(!state.discussion.busy);
        }
        assert!(!state.can_mutate_discussion());

        crate::pull_request_review::test_support::finish_load(
            &mut state,
            loaded(vec![entry("src/main.rs", ChangeKind::Modified)], vec![]),
        );
        assert!(state.can_mutate_discussion());
        let action = state.review_action(Action::Begin(anchor));
        drop(state.update(action));
        assert!(state.discussion.composer.is_some());
    }

    #[test]
    fn offline_cached_review_keeps_a_restored_draft_without_writing_it() {
        use crate::pull_request_review::Action as ReviewAction;

        let mut drafted = ready();
        drop(drafted.update_discussion(Action::Begin(anchor())));
        drafted.discussion.composer.as_mut().unwrap().content =
            text_editor::Content::with_text("Draft written before going offline");
        let drafts =
            serde_json::from_str(&serde_json::to_string(&drafted.local_drafts()).unwrap()).unwrap();

        let (mut state, _) = crate::pull_request_review::test_support::state();
        drop(state.update(ReviewAction::Open(target(1))));
        state.cache_loading = true;
        drop(state.update(ReviewAction::Cached {
            generation: state.generation,
            result: Ok(Some(Arc::new(cache::fixture()))),
        }));
        drop(state.update(ReviewAction::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Err("Offline".into()),
        }));
        state.restore_drafts(drafts, None);
        assert!(state.context.is_none());
        assert!(!state.can_mutate_discussion());
        let dirty = state.cache_dirty;

        for action in [Action::Save, Action::SaveNow, Action::Reanchor] {
            let action = state.review_action(action);
            drop(state.update(action));
            let composer = state
                .discussion
                .composer
                .as_ref()
                .expect("the restored draft stays");
            assert_eq!(
                composer.content.text(),
                "Draft written before going offline"
            );
            assert_eq!(composer.destination, Destination::Line(anchor()));
            assert!(!state.discussion.busy, "no review write may start");
            assert!(!state.discussion.saving_composer);
            assert_eq!(state.cache_dirty, dirty, "no draft rewrite is scheduled");
        }

        // Once GitHub verifies the review, the kept draft can be posted.
        crate::pull_request_review::test_support::finish_load(
            &mut state,
            loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]),
        );
        assert!(state.can_mutate_discussion());
        let action = state.review_action(Action::SaveNow);
        drop(state.update(action));
        assert!(state.discussion.busy, "the restored draft is posted");
        assert!(state.discussion.saving_composer);
    }

    #[test]
    fn offline_cached_review_reveals_a_restored_file_draft_without_writing_it() {
        use crate::pull_request_review::Action as ReviewAction;

        let mut drafted = ready();
        drop(drafted.update_discussion(Action::BeginFile("file.rs".into())));
        drafted.discussion.composer.as_mut().unwrap().content =
            text_editor::Content::with_text("File note written before going offline");
        let drafts =
            serde_json::from_str(&serde_json::to_string(&drafted.local_drafts()).unwrap()).unwrap();

        let (mut state, _) = crate::pull_request_review::test_support::state();
        drop(state.update(ReviewAction::Open(target(1))));
        state.cache_loading = true;
        drop(state.update(ReviewAction::Cached {
            generation: state.generation,
            result: Ok(Some(Arc::new(cache::fixture()))),
        }));
        drop(state.update(ReviewAction::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Err("Offline".into()),
        }));
        state.restore_drafts(drafts, None);
        drop(state.take_effects());
        assert!(!state.has_discussion_authority());
        assert!(state.drafting_file("file.rs"));

        // The file comment control stays live for its own draft offline, and
        // only for it.
        assert!(state.file_comment_enabled("file.rs", false));
        assert!(!state.file_comment_enabled("file.rs", true));
        assert!(!state.file_comment_enabled("src/main.rs", false));
        let action = state.review_action(Action::BeginFile("file.rs".into()));
        drop(state.update(action));
        assert_eq!(state.take_effects(), [Effect::RevealFileDiscussion]);
        let composer = state.discussion.composer.as_ref().expect("the draft stays");
        assert_eq!(
            composer.content.text(),
            "File note written before going offline"
        );
        assert_eq!(composer.destination, Destination::File("file.rs".into()));
        assert!(!state.discussion.busy, "revealing the draft posts nothing");
    }

    mod reanchor_receipt_tests {
        use super::*;
        use crate::pull_request_review::Action as ReviewAction;
        use cosmic::iced::futures::StreamExt;

        const BODY: &str = "Keep this saved line draft";

        async fn outputs(task: ActionTask) -> Vec<ReviewAction> {
            let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                return Vec::new();
            };
            tokio::time::timeout(Duration::from_secs(10), async move {
                let mut outputs = Vec::new();
                while let Some(effect) = stream.next().await {
                    if let iced::runtime::Action::Output(action) = effect {
                        outputs.push(action);
                    }
                }
                outputs
            })
            .await
            .expect("the owned Git/cache fixture must finish")
        }

        async fn finish_cache(state: &mut State, task: ActionTask) {
            let receipts = outputs(task).await;
            assert_eq!(receipts.len(), 1, "one real cache write must finish");
            for receipt in receipts {
                let ReviewAction::CacheSaved { result, .. } = &receipt else {
                    panic!("expected the cache's actual receipt, got {receipt:?}");
                };
                assert!(result.is_ok(), "{result:?}");
                drop(state.update(receipt));
            }
            assert!(!state.drafts_need_save());
            assert!(state.restart_blocker().is_none());
        }

        fn git(root: &Path, arguments: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Review fixture",
                    "-c",
                    "user.email=review-fixture@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .arg("-C")
                .arg(root)
                .args(arguments)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "fixture git {arguments:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        async fn saved_draft() -> (tempfile::TempDir, State, Loaded, Loaded) {
            let directory = tempfile::tempdir().unwrap();
            git(directory.path(), &["init", "--quiet"]);
            let commit = |text: &str| {
                std::fs::write(directory.path().join("file.rs"), text).unwrap();
                git(directory.path(), &["add", "--", "file.rs"]);
                git(directory.path(), &["commit", "--quiet", "-m", "fixture"]);
                Oid::parse(git(directory.path(), &["rev-parse", "HEAD"])).unwrap()
            };
            let base = commit("base\n");
            let old_head = commit("a\nb\nc\nd\ne\nf\ng\nh\n");
            let new_head = commit("inserted\na\nb\nc\nd\ne\nf\ng\nh\n");
            let load = |head: Oid| {
                let mut load = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
                load.context.head_oid = head.as_str().to_owned();
                load.context.base_oid = base.as_str().to_owned();
                load.pull_request.head_ref_oid = head.as_str().to_owned();
                load.pull_request.base_ref_oid = Some(base.as_str().to_owned());
                load.range.head = head;
                load.range.base_tip = base.clone();
                load.range.merge_base = base.clone();
                load
            };
            let old = load(old_head);
            let current = load(new_head);
            let mut state = ready();
            state.cache = Some(Arc::new(cache::JsonStore::new(
                directory.path().join("review-cache.json"),
            )));
            state.target = Some(ReviewTarget {
                worktree: directory.path().to_path_buf(),
                pull_request: Arc::new(old.pull_request.clone()),
                ..target(1)
            });
            state.adopt(&old);
            let save = state.update(ReviewAction::Discussion(Action::Begin(anchor())));
            finish_cache(&mut state, save).await;
            let save = state.update(ReviewAction::Discussion(Action::Composer(
                text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(BODY.into()))),
            )));
            finish_cache(&mut state, save).await;
            state.adopt(&current);
            // Finish the refresh's real cache write before starting the mapping.
            let save = state.update(ReviewAction::Discussion(Action::Preview));
            finish_cache(&mut state, save).await;
            (directory, state, old, current)
        }

        async fn mapped_receipt(task: ActionTask) -> ReviewAction {
            let mut receipts = outputs(task).await;
            assert_eq!(receipts.len(), 1, "one real mapping receipt expected");
            let receipt = receipts.pop().unwrap();
            assert!(matches!(
                receipt,
                ReviewAction::Discussion(Action::Reanchored { .. })
            ));
            receipt
        }

        #[tokio::test]
        async fn reanchor_receipts_after_close_do_not_dirty_an_empty_review_or_block_reopening() {
            for success_queued_before_close in [true, false] {
                let (_directory, mut state, old, _) = saved_draft().await;
                let original = state.target.clone().unwrap();
                let mapping = state.update(ReviewAction::Discussion(Action::Reanchor));
                let (queued, pending) = if success_queued_before_close {
                    (Some(mapped_receipt(mapping).await), None)
                } else {
                    (None, Some(mapping))
                };
                assert!(!state.discussion_is_busy());
                assert!(!state.drafts_need_save());
                let order = state.cache_order;
                let closed = state.update(ReviewAction::Close);
                assert!(outputs(closed).await.is_empty());
                assert!(state.target.is_none() && state.range.is_none());
                assert!(state.discussion.composer.is_none());

                let receipt = match queued {
                    Some(receipt) => receipt,
                    None => mapped_receipt(pending.unwrap()).await,
                };
                let ReviewAction::Discussion(Action::Reanchored { result, .. }) = &receipt else {
                    unreachable!()
                };
                assert_eq!(result.is_ok(), success_queued_before_close, "{result:?}");
                let ignored = state.update(receipt);
                assert!(outputs(ignored).await.is_empty(), "no orphan cache save");
                assert!(state.target.is_none() && state.range.is_none());
                assert!(state.discussion.composer.is_none());
                assert!(!state.drafts_need_save());
                assert!(state.restart_blocker().is_none());
                assert_eq!(state.cache_order, order);

                let mut another = target(2);
                another.worktree = original.worktree.clone();
                drop(state.update(ReviewAction::Open(another)));
                assert_eq!(state.target.as_ref().unwrap().pull_request.number, 2);
                drop(state.update(ReviewAction::Close));
                drop(state.update(ReviewAction::Open(original)));
                let composer = state.discussion.composer.as_ref().unwrap();
                assert_eq!(composer.content.text(), BODY);
                assert_eq!(composer.destination, Destination::Line(anchor()));
                assert_eq!(composer.authority.context, old.context);
                assert_eq!(composer.range.as_ref(), Some(&old.range));
                assert!(state.restart_blocker().is_none());
            }
        }

        #[tokio::test]
        async fn current_reanchor_success_saves_its_change_but_failure_keeps_the_saved_draft() {
            let (_directory, mut state, old, current) = saved_draft().await;
            let mapping = state.update(ReviewAction::Discussion(Action::Reanchor));
            let receipt = mapped_receipt(mapping).await;
            let mut failed = receipt.clone();
            let ReviewAction::Discussion(Action::Reanchored { result, .. }) = &mut failed else {
                unreachable!()
            };
            *result = Err("The anchor is ambiguous; choose its new line.".into());
            let unchanged = state.update(failed);
            assert!(outputs(unchanged).await.is_empty());
            assert!(!state.drafts_need_save());
            assert!(state.restart_blocker().is_none());
            assert_eq!(
                state
                    .discussion
                    .composer
                    .as_ref()
                    .unwrap()
                    .authority
                    .context,
                old.context
            );
            assert!(state.notice.as_ref().unwrap().contains("ambiguous"));

            let save = state.update(receipt);
            assert!(state.drafts_need_save());
            assert!(
                state.restart_blocker().is_some(),
                "the changed draft must save"
            );
            let mut mapped = anchor();
            mapped.start_line += 1;
            mapped.line += 1;
            let composer = state.discussion.composer.as_ref().unwrap();
            assert_eq!(composer.destination, Destination::Line(mapped.clone()));
            assert_eq!(composer.authority.context, current.context);
            assert_eq!(composer.range.as_ref(), Some(&current.range));
            assert_eq!(composer.content.text(), BODY);
            finish_cache(&mut state, save).await;

            let target = state.target.clone().unwrap();
            let cache = state.cache.clone().unwrap();
            let mut reopened = State::new(
                Arc::new(ScriptedApi::new()),
                RepositoryService::system("git"),
            )
            .with_cache(Some(cache));
            let open = reopened.update(ReviewAction::Open(target));
            let mut receipts = outputs(open).await;
            assert_eq!(receipts.len(), 1);
            let receipt = receipts.pop().unwrap();
            assert!(matches!(
                &receipt,
                ReviewAction::Cached {
                    result: Ok(Some(_)),
                    ..
                }
            ));
            // The subsequent live GitHub refresh is outside this local-cache contract.
            drop(reopened.update(receipt));
            let composer = reopened.discussion.composer.as_ref().unwrap();
            assert_eq!(composer.content.text(), BODY);
            assert_eq!(composer.destination, Destination::Line(mapped));
            assert_eq!(composer.authority.context, current.context);
            assert_eq!(composer.range.as_ref(), Some(&current.range));
            assert!(reopened.restart_blocker().is_none());
        }
    }

    #[test]
    fn a_fenced_reanchor_receipt_can_finish_while_an_unrelated_modal_is_open() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        let mut mapped = anchor();
        mapped.line = 12;
        mapped.start_line = 12;
        let callback = crate::pull_request_review::Action::Discussion(Action::Reanchored {
            generation: state.generation,
            composer_revision: state.discussion.composer_revision,
            context: state.context.clone().unwrap(),
            result: Ok(mapped.clone()),
        });
        assert!(
            callback.allowed_while_modal(),
            "the shell must deliver this worker receipt beneath a modal"
        );
        drop(state.update(callback));
        assert_eq!(
            state.discussion.composer.as_ref().unwrap().destination,
            Destination::Line(mapped)
        );
    }

    #[test]
    fn late_reanchor_cannot_retarget_a_replacement_reply() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        let composer_revision = state.discussion.composer_revision;
        let context = state.context.clone().unwrap();
        drop(state.update_discussion(Action::Cancel));
        drop(state.update_discussion(Action::Reply("other-thread".into())));
        state.discussion.composer.as_mut().unwrap().content =
            text_editor::Content::with_text("Reply body stays a reply");
        drop(state.update_discussion(Action::Reanchored {
            generation: state.generation,
            composer_revision,
            context,
            result: Ok(anchor()),
        }));
        let composer = state.discussion.composer.as_ref().unwrap();
        assert_eq!(
            composer.destination,
            Destination::Reply("other-thread".into())
        );
        assert_eq!(composer.content.text(), "Reply body stays a reply");
    }

    #[test]
    fn selecting_another_gutter_anchor_invalidates_an_inflight_mapping() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        let composer_revision = state.discussion.composer_revision;
        let context = state.context.clone().unwrap();
        let mut selected = anchor();
        selected.line = 12;
        selected.start_line = 12;
        drop(state.update_discussion(Action::Begin(selected.clone())));
        drop(state.update_discussion(Action::Reanchored {
            generation: state.generation,
            composer_revision,
            context,
            result: Ok(anchor()),
        }));
        assert_eq!(
            state.discussion.composer.as_ref().unwrap().destination,
            Destination::Line(selected)
        );
    }

    #[test]
    fn same_draft_mapping_preserves_text_typed_while_git_runs() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        let composer_revision = state.discussion.composer_revision;
        let context = state.context.clone().unwrap();
        drop(
            state.update_discussion(Action::Composer(text_editor::Action::Edit(
                text_editor::Edit::Insert('x'),
            ))),
        );
        let mut mapped = anchor();
        mapped.line = 9;
        mapped.start_line = 9;
        drop(state.update_discussion(Action::Reanchored {
            generation: state.generation,
            composer_revision,
            context,
            result: Ok(mapped.clone()),
        }));
        let composer = state.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.destination, Destination::Line(mapped));
        assert_eq!(composer.content.text().trim(), "x");
    }

    #[test]
    fn cursor_and_selection_in_a_draft_do_not_dirty_the_review_cache() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        state.discussion.composer.as_mut().unwrap().content =
            text_editor::Content::with_text("Comment draft");
        state.discussion.summary = text_editor::Content::with_text("Review summary");
        state.cache_dirty = false;
        state.discussion.drafts_saved = true;

        for action in [
            text_editor::Action::Move(text_editor::Motion::Right),
            text_editor::Action::Select(text_editor::Motion::Left),
            text_editor::Action::SelectAll,
            text_editor::Action::Click(cosmic::iced::Point::ORIGIN),
        ] {
            drop(state.update_discussion(Action::Composer(action.clone())));
            assert!(!state.cache_dirty);
            assert!(state.discussion.drafts_saved);

            drop(state.update_discussion(Action::Summary(action)));
            assert!(!state.cache_dirty);
            assert!(state.discussion.drafts_saved);
        }
    }

    #[test]
    fn an_edit_in_a_draft_dirties_the_review_cache() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        let typed = text_editor::Action::Edit(text_editor::Edit::Insert('x'));

        for action in [Action::Composer(typed.clone()), Action::Summary(typed)] {
            state.cache_dirty = false;
            state.discussion.drafts_saved = true;
            drop(state.update_discussion(action));
            assert!(state.cache_dirty);
            assert!(!state.discussion.drafts_saved);
        }

        assert!(
            state
                .discussion
                .composer
                .as_ref()
                .unwrap()
                .content
                .text()
                .contains('x')
        );
        assert!(state.discussion.summary.text().contains('x'));
    }

    #[test]
    fn successful_latest_cache_write_allows_saved_drafts_to_survive_restart() {
        let mut state = ready();
        // A store is present; this test drives its receipt without background I/O.
        let directory = tempfile::tempdir().unwrap();
        state.cache = Some(Arc::new(cache::JsonStore::new(
            directory.path().join("cache"),
        )));
        drop(state.update_discussion(Action::Begin(anchor())));
        state.discussion.composer.as_mut().unwrap().content =
            text_editor::Content::with_text("Saved draft");
        assert!(state.restart_blocker().is_some());
        state.cache_order = 4;
        drop(state.update_inner(super::super::Action::CacheSaved {
            generation: state.generation,
            order: 4,
            draft_version: None,
            result: Ok(()),
        }));
        assert!(state.restart_blocker().is_none());
    }

    #[test]
    fn failed_or_conflicted_cache_write_keeps_the_local_draft_and_restart_fence() {
        let mut state = ready();
        let directory = tempfile::tempdir().unwrap();
        state.cache = Some(Arc::new(cache::JsonStore::new(
            directory.path().join("cache"),
        )));
        drop(state.update_discussion(Action::Begin(anchor())));
        state.discussion.composer.as_mut().unwrap().content =
            text_editor::Content::with_text("Unsaved text");
        state.cache_order = 4;
        drop(state.update_inner(super::super::Action::CacheSaved {
            generation: state.generation,
            order: 4,
            draft_version: Some("new-version".into()),
            result: Err("Draft changed in another window".into()),
        }));
        assert_eq!(
            state.discussion.composer.as_ref().unwrap().content.text(),
            "Unsaved text"
        );
        assert!(state.restart_blocker().is_some());
        assert!(state.cache_save_error);
        drop(state.update_inner(super::super::Action::RetryCacheSave));
        assert!(state.cache_dirty);
        assert!(!state.cache_save_error);
        assert!(!state.discussion.drafts_saved);
    }

    #[test]
    fn local_draft_roundtrip_keeps_text_anchor_and_original_head() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        state.discussion.composer.as_mut().unwrap().content =
            text_editor::Content::with_text("Keep across restart");
        state.discussion.summary = text_editor::Content::with_text("Summary survives");
        let drafts =
            serde_json::from_str(&serde_json::to_string(&state.local_drafts()).unwrap()).unwrap();
        let mut restored = ready();
        restored.restore_drafts(drafts, None);
        let composer = restored.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.content.text(), "Keep across restart");
        assert_eq!(composer.destination, Destination::Line(anchor()));
        assert_eq!(restored.discussion.summary.text(), "Summary survives");
        let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
        next.context.head_oid = "c".repeat(40);
        restored.adopt(&next);
        assert_eq!(
            restored
                .discussion
                .composer
                .as_ref()
                .unwrap()
                .authority
                .context
                .head_oid,
            "a".repeat(40)
        );
        assert_eq!(
            restored
                .discussion
                .composer
                .as_ref()
                .unwrap()
                .content
                .text(),
            "Keep across restart"
        );
    }

    #[tokio::test]
    async fn reanchored_file_draft_restores_its_new_authority_after_restart() {
        use cosmic::iced::futures::StreamExt;

        async fn save(state: &mut State) {
            let mut stream = iced::runtime::task::into_stream(state.persist_cache()).unwrap();
            let mut saved = false;
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    if let super::super::Action::CacheSaved { result, .. } = &action {
                        assert!(result.is_ok(), "{result:?}");
                        saved = true;
                    }
                    drop(state.update_inner(action));
                }
            }
            assert!(saved, "the cache write must finish before restarting");
        }

        let directory = tempfile::tempdir().unwrap();
        let cache_path = directory.path().join("cache");
        let mut state = ready();
        state.cache = Some(Arc::new(cache::JsonStore::new(cache_path.clone())));
        drop(state.update_discussion(Action::BeginFile("file.rs".into())));
        state.discussion.composer.as_mut().unwrap().content =
            text_editor::Content::with_text("Keep this file comment");
        save(&mut state).await;

        let mut current = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
        current.context.head_oid = "d".repeat(40);
        current.pull_request.head_ref_oid = current.context.head_oid.clone();
        current.range.head = Oid::parse(current.context.head_oid.as_str()).unwrap();
        current.range.merge_base = Oid::parse("e".repeat(40)).unwrap();
        state.adopt(&current);
        drop(state.update_discussion(Action::Reanchor));
        // Re-anchoring must persist without another keystroke marking the draft dirty.
        save(&mut state).await;
        let target = state.target.clone().unwrap();
        let key =
            PullRequestKey::new(target.repository.clone(), target.pull_request.number).unwrap();
        drop(state);

        let reopened = cache::JsonStore::new(cache_path);
        let snapshot = cache::Store::load(&reopened, &key).unwrap().unwrap();
        let mut restored = State::new(
            Arc::new(ScriptedApi::new()),
            RepositoryService::system("git"),
        );
        restored.target = Some(target);
        restored.adopt_cache(snapshot);
        restored.adopt(&current);
        let composer = restored.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.content.text(), "Keep this file comment");
        assert_eq!(composer.destination, Destination::File("file.rs".into()));
        assert_eq!(composer.authority.context, current.context);
        assert_eq!(composer.range.as_ref(), Some(&current.range));
        assert_eq!(
            composer.authority.merge_base.as_ref(),
            Some(&current.range.merge_base)
        );
        assert!(!restored.composer_stale(composer));
    }

    #[test]
    fn unresolved_write_receipt_survives_recovery_and_still_fences_mutations() {
        let mut state = ready();
        state.discussion.unknown = Some("The write may have reached GitHub".into());
        let drafts =
            serde_json::from_str(&serde_json::to_string(&state.local_drafts()).unwrap()).unwrap();
        let mut restored = ready();
        restored.restore_drafts(drafts, None);
        assert_eq!(restored.discussion.unknown, state.discussion.unknown);
        assert!(!restored.can_mutate_discussion());
        assert!(restored.restart_blocker().is_some());
    }

    #[test]
    fn empty_comment_submission_explains_refusal_but_empty_approval_is_valid() {
        let mut state = ready();
        drop(state.update_discussion(Action::PrepareSubmit));
        assert!(state.discussion.confirmation.is_none());
        assert!(
            state
                .discussion
                .submit_error
                .as_deref()
                .unwrap()
                .contains("Write a summary")
        );
        drop(state.update_discussion(Action::Event(ReviewEvent::Approve)));
        drop(state.update_discussion(Action::PrepareSubmit));
        assert!(state.discussion.confirmation.is_some());
    }
    #[test]
    fn resolve_and_reply_controls_remain_usable_during_background_refresh() {
        let mut state = ready();
        state.refreshing = true;
        state.discussion.loading = true;
        assert!(state.can_mutate_discussion());
        drop(state.update_discussion(Action::Resolve {
            thread: "thread".into(),
            resolved: true,
        }));
        assert!(
            state.discussion.busy,
            "the action is sent, never dropped by refresh"
        );
        assert!(!state.refreshing);
    }

    #[test]
    fn review_navigation_preserves_drafts_and_blocks_unresolved_writes() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        drop(
            state.update_discussion(Action::Composer(text_editor::Action::Edit(
                text_editor::Edit::Insert('x'),
            ))),
        );
        state.discussion.summary = text_editor::Content::with_text("summary for first PR");
        drop(state.update(super::super::Action::Close));
        assert!(state.target.is_none());
        assert_eq!(state.parked_discussions.len(), 1);
        assert!(
            state.restart_blocker().is_some(),
            "parked drafts still block app exit"
        );
        drop(state.update(super::super::Action::Open(target(2))));
        state.discussion.summary = text_editor::Content::with_text("second PR");
        drop(state.update(super::super::Action::Open(target(1))));
        assert_eq!(state.discussion.summary.text(), "summary for first PR");
        assert_eq!(
            state.discussion.composer.as_ref().unwrap().content.text(),
            "x"
        );
        assert!(
            state.discussion.conversation.is_none(),
            "reload fetched metadata"
        );
        state.discussion.busy = true;
        let generation = state.generation;
        drop(state.update(super::super::Action::Close));
        drop(state.update(super::super::Action::Open(target(2))));
        assert_eq!(state.target.as_ref().unwrap().pull_request.number, 1);
        assert_eq!(
            state.generation, generation,
            "retain ownership of write callbacks"
        );
        state.discussion.busy = false;
        state.discussion.unknown = Some("lost receipt".into());
        drop(state.update(super::super::Action::Close));
        drop(state.update(super::super::Action::Open(target(2))));
        assert_eq!(state.generation, generation);
        assert_eq!(state.discussion.unknown.as_deref(), Some("lost receipt"));
        assert!(!state.can_mutate_discussion());
    }

    #[test]
    fn queued_gutter_action_cannot_create_a_draft_for_a_replaced_target() {
        let mut state = ready();
        let old = state.review_action(Action::Begin(anchor()));
        state.reset_target();
        state.target = Some(target(2));
        state.adopt(&loaded(
            vec![entry("file.rs", ChangeKind::Modified)],
            vec![],
        ));
        state.selected = Some(RepoPath::parse("file.rs").unwrap());
        drop(state.update(old));
        assert!(state.discussion.composer.is_none());
    }

    #[test]
    fn queued_gutter_action_cannot_move_to_a_refreshed_head_of_the_same_pr() {
        let mut state = ready();
        let old = state.review_action(Action::Begin(anchor()));
        let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
        next.context.head_oid = "c".repeat(40);
        state.adopt(&next);
        drop(state.update(old));
        assert!(state.discussion.composer.is_none());
    }

    #[test]
    fn draft_retains_original_commit_authority_across_background_refresh() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
        next.context.head_oid = "c".repeat(40);
        state.adopt(&next);
        assert_eq!(
            state
                .discussion
                .composer
                .as_ref()
                .unwrap()
                .authority
                .context
                .head_oid,
            "a".repeat(40)
        );
        assert_eq!(state.context.as_ref().unwrap().head_oid, "c".repeat(40));
    }

    #[test]
    fn choosing_a_new_line_reanchors_the_kept_draft_to_the_current_head() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        let composer = state.discussion.composer.as_mut().unwrap();
        composer.content = text_editor::Content::with_text("Keep this draft");
        composer.preview = true;
        let mut extended = anchor();
        extended.line = 9;
        drop(state.update_discussion(Action::Begin(extended.clone())));
        let composer = state.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.content.text(), "Keep this draft");
        assert!(composer.preview);
        assert!(matches!(&composer.destination, Destination::Line(a) if a.line == 9));
        drop(state.update_discussion(Action::Reply("another-thread".into())));
        assert!(matches!(
            state.discussion.composer.as_ref().unwrap().destination,
            Destination::Line(_)
        ));
        let mut next = loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]);
        next.context.head_oid = "c".repeat(40);
        state.adopt(&next);
        extended.line = 10;
        drop(state.update_discussion(Action::Begin(extended)));
        let composer = state.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.content.text(), "Keep this draft");
        assert_eq!(composer.authority.context.head_oid, "c".repeat(40));
        assert!(matches!(&composer.destination, Destination::Line(a) if a.line == 10));
    }

    #[test]
    fn a_comment_cannot_join_a_review_of_an_older_head_but_can_post_now() {
        let mut state = ready();
        with_old_head_review(&mut state);
        assert!(state.pending_on_old_head());
        drop(state.update_discussion(Action::Begin(anchor())));
        state.discussion.composer.as_mut().unwrap().content =
            text_editor::Content::with_text("Still doubled?");
        drop(state.update_discussion(Action::Save));
        assert!(!state.discussion.busy, "nothing is sent to GitHub");
        assert_eq!(state.notice.as_deref(), Some(discussion::OLD_HEAD_REVIEW));
        assert!(state.discussion.composer.is_some(), "the draft is kept");
        drop(state.update_discussion(Action::SaveNow));
        assert!(state.discussion.busy, "a single comment needs no review");
        assert_eq!(state.discussion.applied_notice, "Comment posted to GitHub.");
    }

    #[test]
    fn the_composer_opens_the_discard_confirmation_in_the_review_popover() {
        let mut state = ready();
        with_old_head_review(&mut state);
        drop(state.update_discussion(Action::PrepareDiscard));
        assert!(state.discussion.review_open);
        assert!(matches!(
            &state.discussion.discard_confirmation,
            Some((_, review)) if review == "REVIEW_old"
        ));
        drop(state.update_discussion(Action::PrepareSubmit));
        assert!(
            state.discussion.confirmation.is_none() && state.discussion.submit_error.is_some(),
            "an old-head review is discarded, not submitted"
        );
        drop(state.update_discussion(Action::ConfirmDiscard));
        assert!(state.discussion.busy);
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Applied,
        }));
        assert_eq!(state.notice.as_deref(), Some("Pending review discarded."));
        assert!(!state.discussion.review_open, "back to the composer");
    }

    /// Escape or Cancel closes the review popover back on Review, the
    /// control that opened it; a press outside leaves the keyboard alone.
    #[test]
    fn dismissing_the_review_returns_to_its_control() {
        use crate::ui_controls::focuses;
        let mut state = ready();
        let review = state.question_ids.review.clone();
        drop(state.update_discussion(Action::ToggleReview));
        let dismiss = state.review_close().dismiss();
        assert!(matches!(&dismiss, Action::DismissReview(to) if *to == review));
        assert!(focuses(state.update_discussion(dismiss), &review));
        assert!(!state.discussion.review_open);

        drop(state.update_discussion(Action::ToggleReview));
        assert!(!focuses(
            state.update_discussion(Action::CloseReview),
            &review
        ));
        assert!(!state.discussion.review_open);
    }

    #[test]
    fn a_discard_detour_from_the_composer_returns_there_however_it_ends() {
        let mut state = ready();
        with_old_head_review(&mut state);
        drop(state.update_discussion(Action::PrepareDiscard));
        drop(state.update_discussion(Action::CancelDiscard));
        assert!(
            !state.discussion.review_open,
            "Keep review returns to the composer"
        );

        // Started from the popover, Keep review stays there.
        drop(state.update_discussion(Action::ToggleReview));
        drop(state.update_discussion(Action::PrepareDiscard));
        drop(state.update_discussion(Action::CancelDiscard));
        assert!(state.discussion.review_open);
        drop(state.update_discussion(Action::CloseReview));

        // A refusal is reported in the pane, so the popover must not cover it.
        drop(state.update_discussion(Action::PrepareDiscard));
        drop(state.update_discussion(Action::ConfirmDiscard));
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Refused("Review is gone.".into()),
        }));
        assert!(!state.discussion.review_open);
        assert_eq!(state.notice.as_deref(), Some("Review is gone."));
    }

    #[test]
    fn unknown_write_does_not_offer_an_automatic_retry() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        state.discussion.busy = true;
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Unknown("reply lost".into()),
        }));
        assert!(state.discussion.unknown.is_some());
        assert!(!state.can_mutate_discussion());
        drop(state.update_discussion(Action::Save));
        assert!(!state.discussion.busy);
        assert!(
            state.discussion.composer.is_some(),
            "keep the draft visible for comparison with GitHub"
        );
    }

    #[test]
    fn submission_requires_the_open_draft_to_be_saved_or_cancelled() {
        let mut state = ready();
        drop(state.update_discussion(Action::Begin(anchor())));
        drop(state.update_discussion(Action::PrepareSubmit));
        assert!(state.discussion.confirmation.is_none());
        assert!(state.notice.as_deref().unwrap().contains("Save or cancel"));
    }

    /// A draft comment's Edit and Delete are icons in its card that say,
    /// while disabled, why: GitHub's own refusal, or the review write that
    /// has to finish first.
    #[test]
    fn a_draft_comments_disabled_actions_say_why() {
        use crate::github::{PullRequestComment, RemoteValue};
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
        let mut state = ready();
        let comment = PullRequestComment {
            id: Some("comment".into()),
            author: None,
            body: "Rename this".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            url: "https://github.com/owner/repo/pull/1#discussion_r1"
                .parse()
                .unwrap(),
            viewer_did_author: true,
            viewer_can_update: false,
            viewer_can_delete: true,
            comment_state: Some(RemoteValue("PENDING".into())),
        };
        let conversation = PullRequestConversation {
            threads: vec![PullRequestReviewThread {
                id: "thread".into(),
                path: "file.rs".into(),
                line: Some(7),
                start_line: None,
                side: ReviewDiffSide::Right,
                start_side: None,
                outdated: false,
                resolved: false,
                collapsed: false,
                viewer_can_resolve: true,
                viewer_can_unresolve: false,
                comments: vec![comment],
                truncated: false,
            }],
            ..Default::default()
        };
        drop(state.update_discussion(Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(conversation)),
        }));
        let described = |state: &State, name: &str| {
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut element = state.annotation_at("file.rs", None, Some(7), false, None);
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 2_000.0)),
            );
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .map(|node| node.node())
                .find(|node| node.label() == Some(name))
                .unwrap_or_else(|| panic!("{name}"))
                .description()
                .map(str::to_owned)
        };
        assert_eq!(
            described(&state, "Edit draft comment").as_deref(),
            Some("GitHub doesn't allow you to edit this comment")
        );
        assert_eq!(
            described(&state, "Delete draft comment"),
            None,
            "it can be deleted"
        );
        // Waiting wouldn't let the reader edit it, so GitHub's refusal
        // stays the reason while a write is in flight.
        state.discussion.busy = true;
        assert_eq!(
            described(&state, "Edit draft comment").as_deref(),
            Some("GitHub doesn't allow you to edit this comment")
        );
        assert_eq!(
            described(&state, "Delete draft comment").as_deref(),
            Some("Wait for the GitHub write to finish")
        );
    }

    #[test]
    fn thread_index_keeps_sides_and_outdated_discussions_separate() {
        let mut state = ready();
        let thread = |id: &str, side, outdated| PullRequestReviewThread {
            id: id.into(),
            path: "file.rs".into(),
            line: Some(7),
            start_line: None,
            side,
            start_side: None,
            outdated,
            resolved: false,
            collapsed: false,
            viewer_can_resolve: true,
            viewer_can_unresolve: false,
            comments: vec![],
            truncated: false,
        };
        let conversation = PullRequestConversation {
            threads: vec![
                thread("left", ReviewDiffSide::Left, false),
                thread("right", ReviewDiffSide::Right, false),
                thread("outdated", ReviewDiffSide::Right, true),
            ],
            ..Default::default()
        };
        drop(state.update_discussion(Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::new(conversation)),
        }));
        let ids = |old, new, leading| {
            state
                .threads_on("file.rs", old, new, leading)
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(Some(7), None, false), ["left"]);
        assert_eq!(ids(None, Some(7), false), ["right"]);
        assert_eq!(ids(None, None, true), ["outdated"]);
        let fallback = |bounds| {
            state
                .threads_at("file.rs", None, None, true, Some(bounds))
                .map(|thread| thread.id.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(fallback([7, 6]), ["outdated", "right"]);
        assert_eq!(fallback([0, 0]), ["outdated", "left", "right"]);
        assert_eq!(fallback([7, 7]), ["outdated"]);
        drop(state.update_discussion(Action::Reply("right".into())));
        assert!(state.composer_at("file.rs", None, None, true, Some([0, 0])));
        assert!(!state.composer_at("file.rs", None, None, true, Some([7, 7])));
    }

    #[test]
    fn review_popover_is_disclosed_on_demand_and_closing_it_drops_a_confirmation() {
        let mut state = ready();
        state.discussion.summary = text_editor::Content::with_text("Review summary");
        assert!(!state.discussion.review_open, "submission starts hidden");
        drop(state.update_discussion(Action::ToggleReview));
        assert!(state.discussion.review_open);
        drop(state.update_discussion(Action::PrepareSubmit));
        assert!(state.discussion.confirmation.is_some());
        drop(state.update_discussion(Action::CloseReview));
        assert!(!state.discussion.review_open);
        assert!(
            state.discussion.confirmation.is_none(),
            "reopening must not land on a stale confirmation"
        );
    }

    #[test]
    fn a_submitted_review_closes_its_popover_and_resets_the_draft() {
        let mut state = ready();
        drop(state.update_discussion(Action::ToggleReview));
        drop(state.update_discussion(Action::Event(ReviewEvent::Approve)));
        state.discussion.summary = text_editor::Content::with_text("Ship it");
        state.discussion.busy = true;
        state.discussion.submitting = true;
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Applied,
        }));
        assert!(!state.discussion.review_open);
        assert_eq!(state.discussion.event, ReviewEvent::Comment);
        assert!(state.discussion.summary.text().trim().is_empty());
        assert_eq!(state.notice.as_deref(), Some("Review submitted to GitHub."));
    }

    #[test]
    fn a_refused_submission_keeps_the_popover_and_its_draft() {
        let mut state = ready();
        drop(state.update_discussion(Action::ToggleReview));
        state.discussion.summary = text_editor::Content::with_text("Needs work");
        state.discussion.busy = true;
        state.discussion.submitting = true;
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Refused("changed".into()),
        }));
        assert!(state.discussion.review_open);
        assert_eq!(state.discussion.summary.text().trim(), "Needs work");
        assert_eq!(
            state.discussion.submit_error.as_deref(),
            Some("GitHub didn’t accept the review. changed")
        );
        assert!(
            state.notice.is_none(),
            "the refusal belongs in the popover, not under it"
        );
    }

    #[test]
    fn a_refused_comment_keeps_its_notice_through_the_reload_it_starts() {
        let mut state = ready();
        // A private host, so no other test's polling budget can block the reload.
        state.target.as_mut().unwrap().repository =
            GitHubRepoKey::new("refused-notice-reload.invalid", None, "o", "r").unwrap();
        state.discussion.busy = true;
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Refused("pending review belongs to another commit".into()),
        }));
        assert!(state.refreshing, "the outcome reloads the review");
        let reload = Arc::new(loaded(vec![entry("file.rs", ChangeKind::Modified)], vec![]));
        drop(state.update(super::super::Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::clone(&reload)),
        }));
        assert_eq!(
            state.notice.as_deref(),
            Some("pending review belongs to another commit"),
            "the reload must not erase why nothing was posted"
        );
        drop(state.update(super::super::Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(reload),
        }));
        assert!(state.notice.is_none(), "only that one reload keeps it");
    }

    #[test]
    fn a_lost_submission_closes_the_popover_over_its_warning() {
        let mut state = ready();
        drop(state.update_discussion(Action::ToggleReview));
        state.discussion.busy = true;
        state.discussion.submitting = true;
        drop(state.update_discussion(Action::Finished {
            generation: state.generation,
            outcome: Outcome::Unknown("lost".into()),
        }));
        assert!(!state.discussion.review_open);
        assert!(state.discussion.unknown.is_some());
    }

    #[test]
    fn confirming_keeps_the_confirmation_on_screen_while_submitting() {
        let mut state = ready();
        state.discussion.summary = text_editor::Content::with_text("Review summary");
        drop(state.update_discussion(Action::ToggleReview));
        drop(state.update_discussion(Action::PrepareSubmit));
        drop(state.update_discussion(Action::CancelSubmit));
        assert!(state.discussion.confirmation.is_none());
        assert!(state.discussion.review_open);
        drop(state.update_discussion(Action::PrepareSubmit));
        drop(state.update_discussion(Action::ConfirmSubmit));
        assert!(state.discussion.busy && state.discussion.submitting);
        assert!(state.discussion.confirmation.is_some());
        drop(state.update_discussion(Action::CancelSubmit));
        assert!(
            state.discussion.confirmation.is_some(),
            "Back cannot dismiss the confirmation while GitHub is receiving it"
        );
        drop(state.update_discussion(Action::CloseReview));
        assert!(
            state.discussion.review_open,
            "an in-flight submission keeps its progress visible"
        );
    }

    #[test]
    fn drafts_accept_typing_during_a_background_refresh() {
        let mut state = ready();
        drop(state.update_discussion(Action::BeginFile("file.rs".into())));
        state.refreshing = true;
        assert!(state.can_mutate_discussion());
        let typed = text_editor::Action::Edit(text_editor::Edit::Insert('x'));
        drop(state.update_discussion(Action::Composer(typed.clone())));
        drop(state.update_discussion(Action::Summary(typed.clone())));
        assert_eq!(
            state
                .discussion
                .composer
                .as_ref()
                .unwrap()
                .content
                .text()
                .trim(),
            "x"
        );
        assert_eq!(state.discussion.summary.text().trim(), "x");
        // A write in flight replaces the draft when it lands, so it is held.
        state.discussion.busy = true;
        drop(state.update_discussion(Action::Composer(typed)));
        assert_eq!(
            state
                .discussion
                .composer
                .as_ref()
                .unwrap()
                .content
                .text()
                .trim(),
            "x"
        );
        // Preview and Cancel are just as local, but not while a write is in
        // flight.
        drop(state.update_discussion(Action::Preview));
        assert!(!state.discussion.composer.as_ref().unwrap().preview);
        drop(state.update_discussion(Action::Cancel));
        assert!(state.discussion.composer.is_some());
        state.discussion.busy = false;
        drop(state.update_discussion(Action::Preview));
        assert!(state.discussion.composer.as_ref().unwrap().preview);
        drop(state.update_discussion(Action::Cancel));
        assert!(state.discussion.composer.is_none());
    }

    #[test]
    fn a_file_comment_opens_above_the_diff_of_the_selected_file_only() {
        let mut state = ready();
        drop(state.update_discussion(Action::BeginFile("other.rs".into())));
        assert!(state.discussion.composer.is_none());
        drop(state.take_effects());

        drop(state.update_discussion(Action::BeginFile("file.rs".into())));
        assert!(matches!(
            &state.discussion.composer.as_ref().unwrap().destination,
            Destination::File(path) if path == "file.rs"
        ));
        assert_eq!(state.take_effects(), [Effect::RevealFileDiscussion]);
        assert!(state.has_leading_annotation("file.rs", [3, 3]));
        assert!(!state.has_annotation("file.rs", Some(1), Some(1), false));

        // One draft at a time: a line comment cannot replace it.
        drop(state.update_discussion(Action::Begin(anchor())));
        assert!(matches!(
            state.discussion.composer.as_ref().unwrap().destination,
            Destination::File(_)
        ));
        // Asking again leads back to the open draft rather than refusing.
        state.notice = None;
        drop(state.update_discussion(Action::BeginFile("file.rs".into())));
        assert_eq!(state.take_effects(), [Effect::RevealFileDiscussion]);
        assert!(state.notice.is_none());
    }

    /// #3430: a comment's preview draws its code in the editor's syntax
    /// theme, and parses only when the reader turns to it.
    #[test]
    fn the_comment_preview_highlights_its_code_in_the_editor_syntax_theme() {
        use crate::settings::EditorSyntaxTheme;
        let mut state = ready();
        state.set_syntax_theme(EditorSyntaxTheme::Mocha);
        drop(state.update_discussion(Action::Begin(anchor())));
        drop(
            state.update_discussion(Action::Composer(text_editor::Action::Edit(
                text_editor::Edit::Paste(Arc::new("```rust\nfn main() {}\n```\n".into())),
            ))),
        );
        let composer = state.discussion.composer.as_ref().unwrap();
        assert!(composer.markdown.is_empty(), "typing parses nothing");

        drop(state.update_discussion(Action::Preview));
        let composer = state.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.markdown.len(), 1);
        assert_eq!(composer.fences.theme(), Some(EditorSyntaxTheme::Mocha));
        assert_eq!(composer.fences.len(), 1);

        state.set_syntax_theme(EditorSyntaxTheme::Auto);
        let composer = state.discussion.composer.as_ref().unwrap();
        assert_eq!(composer.fences.theme(), Some(EditorSyntaxTheme::Auto));
        assert_eq!(
            state.discussion.fences.theme(),
            Some(EditorSyntaxTheme::Auto)
        );

        let parsed = Arc::downgrade(&composer.markdown);
        drop(state.update_discussion(Action::Preview));
        let composer = state.discussion.composer.as_ref().unwrap();
        assert!(!composer.preview);
        assert!(
            parsed.upgrade().is_none(),
            "closing drops the parsed document"
        );
        assert!(composer.markdown.is_empty());
        assert_eq!(composer.fences.len(), 0);

        drop(state.update_discussion(Action::Preview));
        let composer = state.discussion.composer.as_ref().unwrap();
        assert!(composer.preview);
        assert_eq!(composer.markdown.len(), 1);
        assert_eq!(composer.fences.len(), 1);
    }
}
