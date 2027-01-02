//! Shared discussion state and widgets for the workspace and standalone editor.
use super::discussion::{Anchor, Authority, Mutation, Outcome};
use super::lost_answer::{self, Found, Lookup, Missed, Search, Sought};
use super::*;
use crate::github::{
    PullRequestConversation, PullRequestReviewThread, ReviewEvent, SubmitReviewRequest,
};
use crate::repository_widget::{CommentRoom, DiffMoves};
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
    /// Goes to a discussion where it is in the changes.
    ShowThread(String),
    Composer(text_editor::Action),
    Preview,
    Cancel,
    /// Takes up the comment that was last cancelled or deleted.
    Undo,
    /// Goes to the comment being written.
    ShowComposer,
    /// [`Self::ShowComposer`] on this file, for a comment that shows above
    /// every file while the one open can't show it.
    ShowComposerOn(RepoPath),
    /// Puts the comment being written on the clipboard.
    CopyComposer,
    /// Lets go of it, and offers the one before it.
    Forget,
    Save,
    SaveNow,
    Reanchor,
    Reanchored {
        generation: u64,
        composer_revision: u64,
        /// Boxed: this is the review's largest message.
        context: Box<ReviewContext>,
        result: Result<Anchor, String>,
        /// Whether the person has gone to a file that isn't the review's by
        /// now, or to none; [`State::apply_action`] knows.
        away: bool,
    },
    PrepareDiscard,
    ConfirmDiscard,
    CancelDiscard,
    Summary(text_editor::Action),
    /// Writes in the comment box beneath the description.
    CommentBox(text_editor::Action),
    /// Posts what is in the comment box on the pull request itself.
    PostComment,
    /// Hands what is in the comment box to an agent's chat, unsent.
    AskAgent,
    /// [`Self::AskAgent`] is answered: this text of the box is in a chat now,
    /// or none of it is.
    HandedOver(Option<String>),
    /// Quotes this discussion in an agent's chat, unsent.
    AskAboutThread(String),
    /// Quotes the checks that didn't pass in an agent's chat, unsent.
    AskAboutChecks,
    /// Sends what is in the comment box to the agent that made the pull
    /// request, or with nothing in it goes on to the next one in the list.
    Send,
    /// Goes on through the list the pull request was opened from.
    GoOn {
        forward: bool,
    },
    /// Turns the page of the description above the box.
    TurnPage {
        forward: bool,
    },
    /// A key that goes on through the list, still held down.
    HeldKey,
    /// Gives the keyboard back to that list.
    BackToList,
    /// Marks the pull request for stewarding, or takes it off the queue.
    ToggleSteward,
    /// Puts a comment that wasn't sent, or that the person takes back, in the
    /// box before what is there, naming the one the shell is to forget.
    PutBack {
        comment: Option<uuid::Uuid>,
        text: String,
    },
    /// Has the shell forget a comment that may have arrived.
    DropComment(uuid::Uuid),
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
    /// What GitHub shows of the write whose answer was lost.
    Found {
        generation: u64,
        found: Found,
    },
    /// Looks for it once more.
    LookAgain,
    /// The person says whether it is there, which GitHub couldn't.
    Settle {
        arrived: bool,
    },
    OpenLink(String),
}

pub use cagents::review_cache::Destination;

struct Composer {
    authority: Authority,
    range: Option<PullRequestRange>,
    destination: Destination,
    content: text_editor::Content<cosmic::Renderer>,
    /// What the comment it edits said on GitHub when the person last saw it.
    /// It may have changed or gone since. Unknown for a draft saved without.
    original: Option<String>,
    /// The person was told that the comment has changed, and sees how once it
    /// is read again.
    outdated: bool,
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
    fn parse(&mut self, theme: crate::settings::SyntaxTheme) {
        self.markdown = crate::code_fence::parse(&self.content.text());
        self.fences.sync(theme, [&self.markdown]);
    }
}

/// Why what a draft answers or edits has no place in the changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    /// Its file isn't one the pull request changes.
    Unlisted,
    /// GitHub returned only part of the discussions, without it, or was asked
    /// as another account.
    Unread,
    /// It was deleted.
    Gone,
    /// It may be in a pending review only the account that wrote this can see.
    OtherAccount,
}

/// A comment cancelled or deleted, kept while the review is open.
struct Cancelled {
    /// What became of it, and how it starts.
    said: String,
    composer: Composer,
    /// The line or file it was on, for when what it answered or changed is
    /// gone from there.
    place: Option<Destination>,
    /// The version of the saved drafts another window may have taken this
    /// text from, until they are known to have been cleared from here.
    basis: Option<String>,
    /// Its place among the comments cancelled; a save leaves out those before
    /// it.
    number: u64,
}

/// A save of the drafts.
struct DraftSave {
    version: String,
    /// Whether it holds any, rather than clearing them.
    drafted: bool,
    /// The open comment's text in it.
    text: Option<String>,
    /// How many comments had been cancelled by then.
    cancels: u64,
    /// The version of the saved drafts that what it holds comes from.
    basis: Option<String>,
    /// What became of it, while one made before it has no answer yet.
    answer: Option<DraftSaved>,
}

/// What became of a save of the drafts.
#[derive(Clone, Copy)]
pub(super) enum DraftSaved {
    Kept,
    /// It cleared them, but another window had saved over them, whose stay.
    Overtaken,
    Failed,
}

impl Cancelled {
    fn new(what: &str, composer: Composer, place: Option<Destination>) -> Self {
        const SHOWN: usize = 40;
        let text = composer.content.text();
        let mut start = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some((end, _)) = start.char_indices().nth(SHOWN) {
            start.truncate(end);
            start.push('…');
        }
        Self {
            said: format!("{what}: “{start}”"),
            composer,
            place,
            basis: None,
            number: 0,
        }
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

const AS_IT_IS: &str =
    "GitHub didn’t confirm your last review change. This is the review as GitHub has it now.";

/// What a write to GitHub tells the reader.
#[derive(Clone, Copy)]
struct Write {
    /// Why something else has to wait while GitHub hasn't answered.
    sending: &'static str,
    /// What happened, once GitHub applies it.
    applied: &'static str,
}

impl Default for Write {
    fn default() -> Self {
        Self {
            sending: "Your review change is still being sent. Try again once it's done.",
            applied: "Review updated on GitHub.",
        }
    }
}

impl From<&Mutation> for Write {
    fn from(mutation: &Mutation) -> Self {
        const POSTED: &str = "Comment posted to GitHub.";
        const ADDED: &str = "Added to your pending review.";
        let (sending, applied) = match mutation {
            Mutation::OnPullRequest { .. } => (
                "Your comment is still being sent. Try again once it's posted.",
                POSTED,
            ),
            Mutation::Comment { single: true, .. } | Mutation::FileComment { single: true, .. } => {
                (
                    "Your comment is still being sent. Try again once it's posted.",
                    POSTED,
                )
            }
            Mutation::Comment { .. } | Mutation::FileComment { .. } => (
                "Your comment is still being added to your review. Try again once it's there.",
                ADDED,
            ),
            Mutation::Reply {
                add_to_review: false,
                ..
            } => (
                "Your reply is still being sent. Try again once it's posted.",
                POSTED,
            ),
            Mutation::Reply { .. } => (
                "Your reply is still being added to your review. Try again once it's there.",
                ADDED,
            ),
            Mutation::Edit { .. } => (
                "Your edited comment is still being saved. Try again once it's done.",
                "Comment updated.",
            ),
            Mutation::Delete { .. } => (
                "Your comment is still being deleted. Try again once it's gone.",
                "Pending comment deleted.",
            ),
            Mutation::Discard { .. } => (
                "Your review is still being discarded. Try again once it's gone.",
                "Pending review discarded.",
            ),
            Mutation::Resolve { resolved: true, .. } => (
                "The thread is still being resolved. Try again once it's done.",
                "Thread resolved.",
            ),
            Mutation::Resolve {
                resolved: false, ..
            } => (
                "The thread is still being reopened. Try again once it's done.",
                "Thread reopened.",
            ),
            Mutation::Submit { .. } => (
                "Your review is still being sent. Try again once it's posted.",
                "Review submitted to GitHub.",
            ),
        };
        Self { sending, applied }
    }
}

// What something else has to wait for. Each of these is also said away from
// the review, whose files can be hidden, and the button it names with them.
/// Waits for [`Action::Found`].
const LOOKING: &str =
    "cagents is checking whether your last review change reached GitHub. Try again once it's done.";
/// Waits for [`Action::Settle`].
const UNCONFIRMED: &str = "It isn't known whether your last review change reached GitHub. The pull request's page says more, and can check again.";
/// What to say when the pull request changed under a draft at `destination`,
/// and the button that brings the draft up to the latest changes.
fn moved_draft(destination: &Destination) -> (&'static str, &'static str) {
    match destination {
        Destination::File(_) => (
            "Your draft is kept, but the pull request has changed. Choose Use the latest changes before posting it.",
            "Use the latest changes",
        ),
        _ => (
            "Your draft is kept, but the changes under it have moved. Choose Find its line again, or pick the new line beside the code.",
            "Find its line again",
        ),
    }
}

/// How a refused submission starts while a rate limit keeps the pending
/// comments from being read again.
const UNREAD: &str =
    "Nothing was submitted, because your pending comments can’t be read again yet.";
/// Waits for a draft that couldn't be saved. Trying again doesn't always
/// help, and the reason, which is beside the button, says what does.
const UNSAVED: &str = "Your review draft couldn't be saved. The reason and Retry saving draft are at the top of the pull request's page.";
const SAVING: &str = "Your review draft is still being saved. Try again in a moment.";
const EARLY: &str = "What you wrote on a pull request before it loaded isn't saved. Open that pull request again, then send it or clear it.";
const CHECKING_OUT: &str = "This pull request is still being checked out. Try again once it's done, or press Cancel checkout at the top of its page.";
/// [`CHECKING_OUT`] where the review is in a panel, over its files.
const CHECKING_OUT_IN_PANEL: &str = "This pull request is still being checked out. Try again once it's done, or press Cancel checkout above the review's files. If they're hidden, press Show review files first.";

/// The discussion of a review that is opening, asked for beside the review
/// itself, which says who reads it and which lines it is on.
pub(super) enum Ahead {
    Reading,
    Read(Arc<PullRequestConversation>),
    /// The review is here, and shows it once it is.
    Awaited,
}

pub(super) struct DiscussionState {
    pub(super) ahead: Option<Ahead>,
    /// When GitHub last changed the pull request, as known when `ahead` was
    /// asked for.
    ahead_of: Option<String>,
    revision: u64,
    pub(super) conversation: Option<Arc<PullRequestConversation>>,
    /// The account `conversation` was read as. Another one's pending comments
    /// aren't in it.
    read_as: Option<String>,
    threads: HashMap<String, FileThreads>,
    markdown: HashMap<String, Arc<[markdown::Item]>>,
    /// The fences of every comment in [`Self::markdown`].
    fences: crate::code_fence::Fences,
    expanded: BTreeSet<String>,
    composer: Option<Composer>,
    /// The last one is the first taken up again.
    cancelled: Vec<Cancelled>,
    /// The comment being deleted, with a draft of its text.
    deleting: Option<(String, Cancelled)>,
    /// Whether the write being sent, or last sent, is that deletion.
    delete_sent: bool,
    /// The submission surface is disclosed on demand rather than parked
    /// under every diff.
    review_open: bool,
    discard_confirmation: Option<(Authority, String)>,
    /// Why GitHub refused the last submission, shown inside the popover.
    submit_error: Option<String>,
    summary: text_editor::Content<cosmic::Renderer>,
    /// The account the summary was begun as, which alone submits it. Means
    /// nothing while the summary is blank.
    summary_by: Option<String>,
    /// The comment box beneath the description.
    comment: text_editor::Content<cosmic::Renderer>,
    /// What was typed there before the pull request had loaded, and with it
    /// the text kept from last time, which this then joins.
    early: text_editor::Content<cosmic::Renderer>,
    /// `early` went on from that text, so it replaces it instead.
    early_replaces: bool,
    /// The same of the comment.
    comment_by: Option<String>,
    /// Either was found out since the drafts were saved.
    drafts_claimed: bool,
    /// Why the comment box's last comment wasn't posted.
    comment_error: Option<String>,
    /// What is in the comment box is on its way to a chat.
    asking: bool,
    event: ReviewEvent,
    confirmation: Option<(
        Authority,
        SubmitReviewRequest,
        Vec<discussion::PendingComment>,
    )>,
    busy: bool,
    submitting: bool,
    /// The draft the write in flight, or the last one, carries.
    sent: Option<cache::Sent>,
    /// The version of the drafts that is saved as being sent while the write
    /// is in flight.
    receipt: Option<String>,
    discarding: bool,
    /// The open discard confirmation was reached from the composer.
    discard_from_composer: bool,
    /// The write in flight, or the last one.
    write: Write,
    unknown: Option<String>,
    /// Who sent that write, and when.
    sending: Option<cache::Sending>,
    /// What it asked for, where that is none of the drafts.
    asked: Option<Sought>,
    /// How far finding out what became of `unknown` is.
    lookup: Lookup,
    /// Whether this window sent the last write, and so knows that nothing
    /// waits for its answer any more once it is `unknown`.
    sent_here: bool,
    /// The writes that turned out not to be on GitHub.
    missed: Vec<Missed>,
    pub(super) loading: bool,
    /// A write may have changed the pending comments since they were read.
    rewritten: bool,
    drafts_saved: bool,
    /// This discussion was restored from a parked draft for this pull request,
    /// so a late cache snapshot must not overwrite or resurrect it.
    parked_draft: bool,
    /// Fences asynchronous anchor mapping to the draft and destination it read.
    composer_revision: u64,
    /// The version of the saved drafts what is written here comes from.
    cache_version: Option<String>,
    /// The comment's text in that version.
    cache_text: Option<String>,
    /// The saves of the drafts not answered yet, the latest last.
    saving: Vec<DraftSave>,
    /// How many written comments were cancelled.
    cancels: u64,
    /// The comment gets the keyboard once the changes it is in are read, or
    /// the pane's title if they can't be.
    pub(super) focus_waits: bool,
    /// Those changes couldn't be read the last time, so the pane's title has it
    /// until they are.
    pub(super) focus_failed: bool,
    /// Gives back the keyboard once the discussion is read after a write, which
    /// may take away the control that asked for it.
    returns_to: Option<Effect>,
    /// The comment's box was just scrolled to.
    pub(super) settling: Option<Settling>,
    /// A message has just come up above the diff, which gets lower.
    lowered: bool,
}

/// How long after a comment's box was scrolled to its measured height still
/// scrolls to it again. It is measured with the next frame.
const SETTLES_WITHIN: Duration = Duration::from_millis(500);

/// A comment's box that was scrolled to before the diff knew its height. The
/// diff keeps the line at its top as it learns it, which in a low pane is one
/// below the box.
#[derive(Debug, Clone, Copy)]
pub(super) struct Settling {
    since: Instant,
    /// What the diff had done when it was scrolled to.
    diff: Option<DiffMoves>,
    /// Whether the box is shown for its keyboard, or whole if not.
    focused: bool,
}

impl Settling {
    fn new(focused: bool) -> Self {
        Self {
            since: Instant::now(),
            diff: None,
            focused,
        }
    }
}

impl Default for DiscussionState {
    fn default() -> Self {
        Self {
            ahead: None,
            ahead_of: None,
            revision: 0,
            conversation: None,
            read_as: None,
            threads: HashMap::new(),
            markdown: HashMap::new(),
            fences: crate::code_fence::Fences::default(),
            expanded: BTreeSet::new(),
            composer: None,
            cancelled: Vec::new(),
            deleting: None,
            delete_sent: false,
            review_open: false,
            discard_confirmation: None,
            submit_error: None,
            summary: text_editor::Content::new(),
            summary_by: None,
            comment: text_editor::Content::new(),
            early: text_editor::Content::new(),
            early_replaces: false,
            comment_by: None,
            drafts_claimed: false,
            comment_error: None,
            asking: false,
            event: ReviewEvent::Comment,
            confirmation: None,
            busy: false,
            submitting: false,
            sent: None,
            receipt: None,
            discarding: false,
            discard_from_composer: false,
            write: Write::default(),
            unknown: None,
            sending: None,
            asked: None,
            lookup: Lookup::default(),
            sent_here: false,
            missed: Vec::new(),
            loading: false,
            rewritten: false,
            drafts_saved: true,
            parked_draft: false,
            composer_revision: 0,
            cache_version: None,
            cache_text: None,
            saving: Vec::new(),
            cancels: 0,
            focus_waits: false,
            focus_failed: false,
            returns_to: None,
            settling: None,
            lowered: false,
        }
    }
}

impl DiscussionState {
    /// Park only local input; conversations and rendered threads reload on return.
    pub(super) fn into_draft_state(mut self) -> Self {
        let parked_draft = self.has_local_work();
        Self {
            composer: self.composer.take(),
            summary: std::mem::take(&mut self.summary),
            summary_by: self.summary_by.take(),
            comment: std::mem::take(&mut self.comment),
            early: std::mem::take(&mut self.early),
            early_replaces: self.early_replaces,
            comment_by: self.comment_by.take(),
            drafts_claimed: self.drafts_claimed,
            event: self.event,
            review_open: self.review_open,
            drafts_saved: self.drafts_saved,
            parked_draft,
            missed: self.missed,
            cache_version: self.cache_version,
            cache_text: self.cache_text,
            ..Self::default()
        }
    }

    /// Highlights the fences of the comments and of the comment being
    /// written in `theme`, unless they already are.
    pub(super) fn restyle(&mut self, theme: crate::settings::SyntaxTheme) {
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

    /// Whether the conversation is what `viewer` sees of it.
    pub(super) fn is_read_as(&self, viewer: &str) -> bool {
        self.read_as.as_deref() == Some(viewer)
    }

    /// Whether the save about to be made changes the drafts. Drafts saved
    /// without whose they are count as saved, so that nothing waits for that
    /// to be added, or stays held if another window's save had it refused.
    pub(super) fn drafts_go_out(&mut self) -> bool {
        std::mem::take(&mut self.drafts_claimed) || !self.drafts_saved
    }

    #[cfg(test)]
    pub(super) fn composer_revision(&self) -> u64 {
        self.composer_revision
    }

    /// Whether a draft is saved as being sent, or is about to be.
    pub(super) fn has_receipt(&self) -> bool {
        self.receipt.is_some()
    }

    pub(super) fn has_local_work(&self) -> bool {
        self.composer.is_some()
            || !self.summary.text().is_empty()
            || !self.comment.text().is_empty()
    }

    /// Whether anything was typed before the pull request had loaded that
    /// the text kept from last time doesn't say already.
    pub(super) fn has_early_text(&self) -> bool {
        let early = self.early.text();
        !early.trim().is_empty() && !(self.early_replaces && early == self.comment.text())
    }

    /// Has the text kept from last time taken up again before it can be
    /// changed itself.
    fn take_up_draft(&mut self) {
        if !self.early_replaces && self.early.is_empty() && !self.comment.is_empty() {
            self.early = text_editor::Content::with_text(&self.comment.text());
            (self.early).perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            self.early_replaces = true;
        }
    }

    /// Whether there is anything a save of the draft would keep.
    pub(super) fn has_draft(&self) -> bool {
        self.has_local_work() || self.unknown.is_some()
    }

    /// Whether local draft state still needs to be written to the cache.
    pub(super) fn has_unwritten_drafts(&self) -> bool {
        !self.drafts_saved || self.drafts_claimed
    }

    /// Whether cached drafts can be restored into this discussion without
    /// clobbering local work or resurrecting a discarded parked draft.
    pub(super) fn can_restore_drafts(&self) -> bool {
        !self.has_draft() && !self.parked_draft
    }

    fn composer_text(&self) -> Option<String> {
        (self.composer.as_ref()).map(|composer| composer.content.text())
    }

    /// Settles the oldest save of the drafts not settled yet.
    fn settle_save(&mut self, save: DraftSave, answer: DraftSaved) {
        match answer {
            // Nobody else has what never reached the disk. What is written
            // here still comes from what it came from before.
            DraftSaved::Failed => {
                for later in &mut self.saving {
                    if later.basis.as_ref() == Some(&save.version) {
                        later.basis = save.basis.clone();
                    }
                }
                for cancelled in &mut self.cancelled {
                    if cancelled.basis.as_ref() == Some(&save.version) {
                        cancelled.basis = None;
                    }
                }
                if self.cache_version.as_ref() == Some(&save.version) {
                    self.cache_version = save.basis;
                }
            }
            // What was cancelled before then is in no saved draft from here
            // any more, and is only here.
            DraftSaved::Kept => {
                for cancelled in &mut self.cancelled {
                    if cancelled.number <= save.cancels {
                        cancelled.basis = None;
                    }
                }
                if save.drafted {
                    self.cache_version = Some(save.version);
                } else {
                    for later in &mut self.saving {
                        if later.basis == save.basis {
                            later.basis = None;
                        }
                    }
                    self.cache_version = None;
                }
                self.cache_text = save.text;
            }
            // Another window had saved over the drafts this cleared, and may
            // have sent them. What was cancelled of them isn't offered back,
            // and what was taken up again since can't be sent from here too.
            DraftSaved::Overtaken => {
                self.cancelled.retain(|cancelled| {
                    cancelled.basis.is_none() || cancelled.number > save.cancels
                });
                let taken_up =
                    (self.saving.iter()).any(|later| later.drafted && later.basis.is_some());
                if !taken_up {
                    self.cache_version = None;
                    self.cache_text = None;
                }
            }
        }
    }

    /// The version of the saved drafts that holds `text`, which another
    /// window may have taken it from.
    fn saved_as(&self, text: &str) -> Option<String> {
        let same = |saved: &Option<String>| {
            (saved.as_ref()).is_some_and(|saved| saved.trim() == text.trim())
        };
        if same(&self.cache_text) && self.cache_version.is_some() {
            return self.cache_version.clone();
        }
        (self.saving.iter().rev())
            .find(|save| same(&save.text))
            .map(|save| save.version.clone())
    }
}

impl State {
    /// Has the review offer to ask an agent about a discussion or failed
    /// checks, for a shell that carries out [`Effect::AskAbout`].
    #[must_use]
    pub fn with_agents(mut self) -> Self {
        self.agents = true;
        self
    }

    pub(super) fn discussion_is_busy(&self) -> bool {
        self.discussion.busy
    }
    pub(super) fn drafts_need_save(&self) -> bool {
        !self.discussion.drafts_saved
    }

    /// The version of the drafts this window's come from. Clearing them also
    /// clears the ones still being saved.
    pub(super) fn draft_cache_basis(&self) -> Option<String> {
        let discussion = &self.discussion;
        discussion.cache_version.clone().or_else(|| {
            let save = discussion.saving.last()?;
            (!discussion.has_draft()).then(|| save.version.clone())
        })
    }

    /// Notes that the drafts are being saved at `version`, coming from `basis`.
    pub(super) fn drafts_saving(&mut self, version: String, basis: Option<String>) {
        let discussion = &mut self.discussion;
        let save = DraftSave {
            version,
            drafted: discussion.has_draft(),
            text: discussion.composer_text(),
            cancels: discussion.cancels,
            basis,
            answer: None,
        };
        discussion.saving.push(save);
    }

    /// Forgets the save of the drafts at `version`, which a newer one replaced
    /// before it was written. No other window can have taken anything from it,
    /// but one may have from an earlier save of the same text.
    pub(super) fn draft_save_withdrawn(&mut self, version: &str) {
        let discussion = &mut self.discussion;
        let Some(index) = (discussion.saving.iter()).position(|save| save.version == version)
        else {
            return;
        };
        let save = discussion.saving.remove(index);
        // Drafts that count as saved were in it to add whose they are.
        discussion.drafts_claimed |= discussion.drafts_saved;
        if discussion.cache_version.as_deref() == Some(version) {
            discussion.cache_version = save.basis;
            let earlier = (discussion.composer_text()).and_then(|text| discussion.saved_as(&text));
            if earlier.is_some() {
                discussion.cache_version = earlier;
            }
        }
        let mut cancelled = std::mem::take(&mut discussion.cancelled);
        for cancelled in &mut cancelled {
            if cancelled.basis.as_deref() == Some(version) {
                cancelled.basis = discussion.saved_as(&cancelled.composer.content.text());
            }
        }
        discussion.cancelled = cancelled;
    }

    /// What became of the drafts saved at `version`. Answers are taken in the
    /// order the saves were made, as what one means depends on those before it.
    pub(super) fn draft_save_answered(&mut self, version: &str, answer: DraftSaved) {
        let discussion = &mut self.discussion;
        let Some(save) = (discussion.saving.iter_mut()).find(|save| save.version == version) else {
            return;
        };
        save.answer = Some(answer);
        while let Some(answer) = discussion.saving.first().and_then(|save| save.answer) {
            let save = discussion.saving.remove(0);
            discussion.settle_save(save, answer);
        }
    }

    pub(super) fn drafts_cache_saved(&mut self) {
        self.discussion.drafts_saved = true;
        self.discussion.parked_draft = false;
        self.drop_unsaved_notice();
    }

    pub(super) fn local_drafts(&self) -> Option<cache::Drafts> {
        self.discussion.has_draft().then(|| cache::Drafts {
            composer: self
                .discussion
                .composer
                .as_ref()
                .map(|composer| cache::Draft {
                    context: composer.authority.context.clone(),
                    range: composer.range.clone(),
                    destination: composer.destination.clone(),
                    body: composer.content.text(),
                    original: composer.original.clone(),
                }),
            summary: self.discussion.summary.text(),
            event: self.discussion.event,
            unknown: self.discussion.unknown.clone(),
            sent: self.discussion.unknown.as_ref().and(self.discussion.sent),
            sending: (self.discussion.unknown.as_ref())
                .and_then(|_| self.discussion.sending.clone()),
            missed: self.missed_drafts(),
            comment: self.discussion.comment.text(),
            summary_by: written_by(&self.discussion.summary, &self.discussion.summary_by)
                .map(str::to_owned),
            comment_by: written_by(&self.discussion.comment, &self.discussion.comment_by)
                .map(str::to_owned),
        })
    }
    pub(super) fn restore_drafts(
        &mut self,
        drafts: Option<cache::Drafts>,
        version: Option<String>,
    ) {
        if !self.discussion.can_restore_drafts() {
            return;
        }
        self.discussion.drafts_saved = true;
        self.drafts_dirty = false;
        self.discussion.cache_version = version.filter(|_| drafts.is_some());
        let (Some(drafts), Some(target)) = (drafts, self.target.clone()) else {
            return;
        };
        self.discussion.summary = text_editor::Content::with_text(&drafts.summary);
        self.discussion.comment = text_editor::Content::with_text(&drafts.comment);
        self.discussion.summary_by = drafts.summary_by;
        self.discussion.comment_by = drafts.comment_by;
        // What is written next goes on from it.
        for draft in [&mut self.discussion.summary, &mut self.discussion.comment] {
            draft.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        }
        self.discussion.cache_text = drafts.composer.as_ref().map(|draft| draft.body.clone());
        self.discussion.event = drafts.event;
        self.discussion.unknown = drafts.unknown;
        self.discussion.sent = drafts.sent;
        self.discussion.sending = drafts.sending;
        self.discussion.composer = drafts.composer.map(|draft| Composer {
            authority: Authority {
                target,
                context: draft.context,
                merge_base: draft.range.as_ref().map(|range| range.merge_base.clone()),
            },
            range: draft.range,
            destination: draft.destination,
            content: text_editor::Content::with_text(&draft.body),
            original: draft.original,
            outdated: false,
            preview: false,
            markdown: Arc::default(),
            fences: crate::code_fence::Fences::default(),
        });
        self.discussion.sent_here = false;
        self.discussion.lookup = Lookup::Due;
        self.discussion.missed = (drafts.missed.into_iter())
            .filter_map(|missed| {
                Some(Missed {
                    search: self.search(self.drafted(missed.sent)?, missed.sending)?,
                    told: missed.told,
                })
            })
            .collect();
    }

    /// Takes a summary or comment without an account for `viewer`'s, and has
    /// that saved with it. Drafts saved before their account was kept come
    /// without one.
    pub(super) fn claim_drafts(&mut self, viewer: &str) {
        let discussion = &mut self.discussion;
        for (text, by) in [
            (&discussion.summary, &mut discussion.summary_by),
            (&discussion.comment, &mut discussion.comment_by),
        ] {
            if by.is_none() && !is_blank(text) {
                *by = Some(viewer.to_owned());
                discussion.drafts_claimed = true;
            }
        }
        self.cache_dirty |= discussion.drafts_claimed;
    }

    /// Local review input and write receipts must survive until explicitly resolved.
    pub fn restart_blocker(&self) -> Option<&'static str> {
        if self.existing_checkout.busy() {
            Some("A pull request is still being checked out. Try again once it's done.")
        } else if self.discussion.busy {
            Some(self.discussion.write.sending)
        } else if let Some(unsettled) = self.unsettled() {
            Some(unsettled)
        } else if (self.discussion.has_local_work() && self.cache.is_none())
            || self.waits_for_draft()
            || self.parked_discussions.iter().any(|(_, discussion)| {
                discussion.has_local_work() && (!discussion.drafts_saved || self.cache.is_none())
            })
        {
            Some(self.unsaved_draft())
        } else if self.discussion.has_early_text()
            || (self.parked_discussions.iter()).any(|(_, discussion)| discussion.has_early_text())
        {
            Some(EARLY)
        } else {
            None
        }
    }

    /// Why a draft not saved on this computer has to wait, and what saves it.
    fn unsaved_draft(&self) -> &'static str {
        if self.cache.is_none() {
            "A review draft can't be saved here. Post it, or cancel or clear it, first."
        } else if self.unsaved_draft_reason().is_some() {
            UNSAVED
        } else {
            SAVING
        }
    }

    /// Whether a draft save can run now or is waiting on an in-flight load to
    /// supply the snapshot it needs.
    fn draft_save_active(&self) -> bool {
        self.has_cache_snapshot() || self.cache_loading || self.load == LoadState::Loading
    }

    /// Whether leaving has to wait for the draft to be saved. The write that
    /// takes a discarded one off this computer is waited for too, but holds
    /// nothing once it failed or can't run: there is no text left to lose, and
    /// the next save tries it again.
    pub(super) fn waits_for_draft(&self) -> bool {
        self.cache.is_some()
            && self.drafts_need_save()
            && (self.discussion.has_draft()
                || (self.cache_save_error.is_none() && self.draft_save_active()))
    }

    /// What kept the draft from being saved, while it still isn't.
    pub(super) fn unsaved_draft_reason(&self) -> Option<&str> {
        if !self.drafts_need_save() || !self.discussion.has_draft() {
            return None;
        }
        self.cache_save_error.as_deref().or_else(|| {
            (self.cache.is_some() && !self.draft_save_active())
                .then_some("This pull request hasn't loaded yet.")
        })
    }

    /// Updates or drops an unsaved-draft refusal once the load that could have
    /// supplied a cache snapshot fails.
    pub(super) fn settle_unloaded_draft_notice(&mut self) {
        if !self.waits_for_draft() {
            self.drop_unsaved_notice();
        } else if self.notice.as_deref() == Some(SAVING) && self.unsaved_draft_reason().is_some() {
            self.notice = Some(UNSAVED.into());
        }
    }

    /// Forgets that a draft couldn't be saved once it is discarded, as its
    /// removal is about to be written.
    pub(super) fn forget_discarded_draft(&mut self) {
        if !self.discussion.has_draft() {
            self.cache_save_error = None;
            self.drop_unsaved_notice();
        }
    }

    /// Whether something was refused because the draft isn't saved.
    pub(super) fn held_by_unsaved_draft(&self) -> bool {
        matches!(self.notice.as_deref(), Some(UNSAVED | SAVING))
    }

    /// Takes back a refusal that no longer holds.
    pub(super) fn drop_unsaved_notice(&mut self) {
        if self.held_by_unsaved_draft() {
            self.notice = None;
        }
    }

    pub(super) fn block_discussion_navigation(&mut self) -> bool {
        if self.existing_checkout.busy() {
            let paged = self.description.is_some();
            self.notice = Some(
                if paged {
                    CHECKING_OUT
                } else {
                    CHECKING_OUT_IN_PANEL
                }
                .into(),
            );
            return true;
        }
        let message = if self.discussion.busy {
            Some(self.discussion.write.sending)
        } else if let Some(unsettled) = self.unsettled() {
            Some(unsettled)
        } else if self.waits_for_draft() {
            Some(self.unsaved_draft())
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
        // Owed until it is read, however this one ends.
        self.force_conversation = true;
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

    /// Reads the discussion while the review is still being read.
    pub(super) fn load_discussion_ahead(&mut self) -> ActionTask {
        let owed = self.force_conversation;
        let reading = self.load_discussion();
        self.force_conversation = owed;
        self.discussion.ahead_of = self
            .target
            .as_ref()
            .map(|target| target.pull_request.updated_at.clone());
        self.discussion.loading = false;
        self.discussion.ahead = Some(Ahead::Reading);
        reading
    }

    /// Shows, now that the review is here, the discussion that was asked for
    /// beside it, or has it shown once it arrives. `None` if there is none.
    pub(super) fn show_discussion_ahead(&mut self) -> Option<ActionTask> {
        let ahead = self.discussion.ahead.replace(Ahead::Awaited);
        match ahead {
            Some(Ahead::Read(conversation)) => Some(self.update_discussion(Action::Loaded {
                generation: self.generation,
                load: self.load_generation,
                result: Ok(conversation),
            })),
            Some(Ahead::Reading | Ahead::Awaited) => {
                self.discussion.loading = true;
                Some(ActionTask::none())
            }
            None => {
                self.discussion.ahead = None;
                None
            }
        }
    }

    fn authority(&self) -> Option<Authority> {
        Some(Authority {
            target: self.target.clone()?,
            context: self.context.clone()?,
            merge_base: self.range.as_ref().map(|range| range.merge_base.clone()),
        })
    }

    /// A new draft at `destination` of the review as it is now.
    fn compose(&self, destination: Destination, body: &str) -> Composer {
        let mut content = text_editor::Content::with_text(body);
        content.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        let original = matches!(destination, Destination::Edit(_)).then(|| body.to_owned());
        Composer {
            authority: self.authority().expect("loaded review authority"),
            range: self.range.clone(),
            destination,
            content,
            original,
            outdated: false,
            preview: false,
            markdown: Arc::default(),
            fences: crate::code_fence::Fences::default(),
        }
    }

    fn comment(
        &self,
        id: &str,
    ) -> Option<(&PullRequestReviewThread, &crate::github::PullRequestComment)> {
        let conversation = self.discussion.conversation.as_ref()?;
        conversation.threads.iter().find_map(|thread| {
            let comment =
                (thread.comments.iter()).find(|comment| comment.id.as_deref() == Some(id))?;
            Some((thread, comment))
        })
    }

    /// The text of comment `id` as a new draft where the comment is.
    fn redraft(&self, id: &str) -> Option<Composer> {
        let (thread, comment) = self.comment(id)?;
        let destination = if thread.comments.len() > 1 {
            Destination::Reply(thread.id.clone())
        } else {
            thread_place(thread)
        };
        Some(self.compose(destination, &comment.body))
    }

    fn thread(&self, id: &str) -> Option<&PullRequestReviewThread> {
        let conversation = self.discussion.conversation.as_ref()?;
        conversation.threads.iter().find(|thread| thread.id == id)
    }

    pub(super) fn review_threads(&self) -> &[PullRequestReviewThread] {
        self.discussion
            .conversation
            .as_ref()
            .map_or(&[], |conversation| &conversation.threads)
    }

    pub(super) fn review_thread(&self, index: usize) -> Option<&PullRequestReviewThread> {
        self.review_threads().get(index)
    }

    /// Goes to the discussion `id` where it is in the changes, or on GitHub if
    /// its file isn't changed any more.
    fn show_thread(&mut self, id: &str) {
        let Some(thread) = self.thread(id) else {
            return;
        };
        let place = thread_place(thread);
        let url = thread.comments.first().map(|comment| comment.url.clone());
        let path = RepoPath::parse(&thread.path)
            .ok()
            .filter(|_| self.lists(&thread.path));
        let Some(path) = path else {
            self.effects.extend(url.map(Effect::OpenUrl));
            return;
        };
        // A resolved one is folded there.
        self.discussion.expanded.insert(id.to_owned());
        self.step_to_file(path);
        self.effects.push(match place {
            Destination::Line(Anchor { side, line, .. }) => u32::try_from(line)
                .map_or(Effect::RevealFileDiscussion, |line| {
                    Effect::RevealLineDiscussion { side, line }
                }),
            _ => Effect::RevealFileDiscussion,
        });
    }

    /// A discussion of the changes among what was said of the pull request:
    /// where it is, which leads there, and what it says unless it is resolved.
    pub(super) fn thread_among_what_was_said<'a>(
        &'a self,
        thread: &'a PullRequestReviewThread,
        calendar: &crate::ui_controls::Calendar,
    ) -> Element<'a, super::Action> {
        let published = || (thread.comments.iter()).filter(|comment| !comment.is_pending());
        let place = match thread.line.filter(|_| !thread.outdated) {
            Some(line) => format!("{}:{line}", thread.path),
            None => thread.path.clone(),
        };
        let state = match (thread.resolved, thread.outdated) {
            (true, _) => {
                let count = comment_count(published().count() as u64);
                Some(format!("Resolved · {count}"))
            }
            (false, true) => Some("Outdated".to_owned()),
            (false, false) => None,
        };
        let leads = widget::button::custom(
            crate::ui_controls::FadeText::caption(place.clone())
                .class(cosmic::theme::Text::Custom(design::muted_text)),
        )
        .class(crate::sidebar::sidebar_button_style(false))
        .name(if self.lists(&thread.path) {
            format!("Show the discussion of {place} in the changes")
        } else {
            format!("Open the discussion of {place} on GitHub")
        })
        .padding(0)
        .on_press(Action::ShowThread(thread.id.clone()));
        let head = widget::row::with_capacity(2)
            .push(widget::container(leads).width(Length::Fill))
            .push_maybe(state.map(design::caption))
            .spacing(space::S)
            .align_y(Alignment::Center);
        let mut card = widget::column::with_capacity(1 + thread.comments.len())
            .push(head)
            .spacing(space::S)
            .width(Length::Fill);
        for comment in published().filter(|_| !thread.resolved) {
            let by =
                (comment.author.as_ref()).map_or("Deleted account", |author| author.login.as_str());
            let who = widget::row::with_capacity(2)
                .push(design::heading(by).width(Length::Fill))
                .push_maybe(
                    comment
                        .created_at
                        .parse()
                        .ok()
                        .map(|at| crate::ui_controls::time_caption(calendar, at)),
                )
                .spacing(space::S)
                .align_y(Alignment::Center);
            card = card.push(
                widget::column::with_capacity(2)
                    .push(who)
                    .push(self.comment_text(comment))
                    .spacing(space::XS),
            );
        }
        if thread.truncated && !thread.resolved {
            card = card.push(design::caption("More comments are available on GitHub."));
        }
        let card: Element<'a, Action> = widget::container(card)
            .padding(space::S)
            .width(Length::Fill)
            .class(design::surface(
                Some(design::raised),
                [design::RADIUS_M; 4],
                false,
            ))
            .into();
        widget::container(card.map(|action| self.review_action(action)))
            .padding(Padding::ZERO.left(super::activity::GUTTER))
            .into()
    }

    /// What `comment` on the changes says.
    fn comment_text<'a>(
        &'a self,
        comment: &'a crate::github::PullRequestComment,
    ) -> Element<'a, Action> {
        let items = (comment.id.as_ref()).and_then(|id| self.discussion.markdown.get(id));
        match items {
            Some(items) => {
                let theme = cosmic::theme::active();
                crate::code_fence::view(
                    items,
                    design::markdown_settings(&theme, design::text_body()),
                    &self.discussion.fences,
                )
                .map(|uri| Action::OpenLink(uri.to_string()))
            }
            None => design::body(&comment.body).into(),
        }
    }

    /// The line or file `composer` is on.
    fn place(&self, composer: &Composer) -> Option<Destination> {
        let thread = match &composer.destination {
            Destination::Reply(id) => self.thread(id)?,
            Destination::Edit(id) => self.comment(id)?.0,
            here => return Some(here.clone()),
        };
        // The thread's line is of a version the draft isn't of.
        Some(if self.composer_stale(composer) {
            Destination::File(thread.path.clone())
        } else {
            thread_place(thread)
        })
    }

    /// Whether `composer` holds something GitHub doesn't.
    fn is_written(&self, composer: &Composer) -> bool {
        let text = composer.content.text();
        let original = match &composer.destination {
            Destination::Edit(id) => (composer.original.as_deref())
                .or_else(|| Some(self.comment(id)?.1.body.as_str()))
                .unwrap_or_default(),
            _ => "",
        };
        !text.trim().is_empty() && !discussion::same_text(&text, original)
    }

    /// Why something else has to wait while it isn't known what became of the
    /// last write.
    fn unsettled(&self) -> Option<&'static str> {
        self.discussion.unknown.as_ref()?;
        Some(match self.discussion.lookup {
            Lookup::Due | Lookup::Looking => LOOKING,
            Lookup::Unread(_) | Lookup::Unclear(_) => UNCONFIRMED,
        })
    }

    /// What the last write would have put on GitHub, if that is still known.
    fn sought(&self) -> Option<Sought> {
        match self.discussion.sent {
            Some(draft) => self.drafted(draft),
            None => self.discussion.asked.clone(),
        }
    }

    /// What sending `draft` as it is now would put on GitHub.
    fn drafted(&self, draft: cache::Sent) -> Option<Sought> {
        let discussion = &self.discussion;
        Some(match draft {
            cache::Sent::Comment => Sought::Comment {
                body: discussion.comment.text(),
            },
            cache::Sent::Summary => Sought::Review {
                id: match &discussion.asked {
                    Some(Sought::Review { id, .. }) => id.clone(),
                    _ => None,
                },
                event: discussion.event,
                body: discussion.summary.text(),
            },
            cache::Sent::Composer => {
                let composer = discussion.composer.as_ref()?;
                let body = composer.content.text();
                match composer.destination.clone() {
                    Destination::Line(anchor) => Sought::Thread {
                        path: anchor.path,
                        on: Some((anchor.side, anchor.line)),
                        body,
                    },
                    Destination::File(path) => Sought::Thread {
                        path,
                        on: None,
                        body,
                    },
                    Destination::Reply(thread) => Sought::Reply { thread, body },
                    Destination::Edit(comment) => Sought::Edit { comment, body },
                }
            }
        })
    }

    fn search(&self, sought: Sought, sending: cache::Sending) -> Option<Search> {
        let target = self.target.as_ref()?;
        Some(Search {
            key: PullRequestKey::new(target.repository.clone(), target.pull_request.number).ok()?,
            sought,
            sending,
        })
    }

    fn lost_write(&self) -> Option<Search> {
        self.search(self.sought()?, self.discussion.sending.clone()?)
    }

    /// Whether `missed` is the write last sent, or the one being sent.
    fn is_missed(&self, missed: &Missed) -> bool {
        (self.sought()).is_some_and(|sought| sought.is_same(&missed.search.sought))
    }

    /// What is saved of the writes that weren't on GitHub.
    fn missed_drafts(&self) -> Vec<cache::Missed> {
        let mut saved: Vec<cache::Missed> = Vec::new();
        for missed in &self.discussion.missed {
            let Some(sent) = missed.search.sought.draft() else {
                continue;
            };
            let unchanged =
                (self.drafted(sent)).is_some_and(|sought| sought.is_same(&missed.search.sought));
            if unchanged && !saved.iter().any(|saved| saved.sent == sent) {
                saved.push(cache::Missed {
                    sent,
                    sending: missed.search.sending.clone(),
                    told: missed.told,
                });
            }
        }
        saved
    }

    /// Looks on GitHub for the write whose answer was lost.
    fn look_for_write(&mut self) -> ActionTask {
        let Some(search) = self.lost_write() else {
            if self.discussion.sent.is_some() {
                let why = "When it was sent isn’t known any more. Is it there?";
                self.discussion.lookup = Lookup::Unclear(why.into());
                return ActionTask::none();
            }
            // No text goes with it, and the review was just read: whatever
            // became of it shows.
            self.settle_write(false, false);
            self.mark_draft_cache_dirty();
            self.notice = Some(AS_IT_IS.into());
            return ActionTask::none();
        };
        self.discussion.lookup = Lookup::Looking;
        let turns_up = search.may_turn_up_for(self.discussion.sent_here);
        let generation = self.generation;
        let found = lost_answer::search(
            search,
            turns_up,
            Arc::clone(&self.api),
            self.cancellation.clone(),
        );
        ActionTask::perform(
            async move {
                super::Action::Discussion(Action::Found {
                    generation,
                    found: found.await,
                })
            },
            |action| action,
        )
    }

    /// Looks for a write whose answer was lost, now that GitHub answers. Once
    /// that failed it waits for the person, whose buttons would go each time.
    pub(super) fn look_for_lost_write(&mut self) -> ActionTask {
        if self.discussion.lookup == Lookup::Due
            && self.discussion.unknown.is_some()
            && !self.discussion.busy
        {
            self.look_for_write()
        } else {
            ActionTask::none()
        }
    }

    /// Takes a write whose sender and time weren't saved with it as sent by
    /// `viewer` some time before the drafts were last saved.
    pub(super) fn date_lost_write(&mut self, viewer: &str, saved_ms: u64) {
        if self.discussion.unknown.is_some() && self.discussion.sending.is_none() {
            self.discussion.sending = Some(cache::Sending {
                by: viewer.to_owned(),
                at_ms: saved_ms,
                undated: true,
            });
        }
    }

    /// What GitHub turned out to have of a write, in the words of what it was.
    fn said_of_write(&self, arrived: bool) -> Option<String> {
        let (what, again) = match self.sought()? {
            Sought::Comment { .. } | Sought::Thread { .. } => ("comment", "post"),
            Sought::Reply { .. } => ("reply", "post"),
            Sought::Edit { .. } => ("edit", "save"),
            Sought::Review { .. } => ("review", "submit"),
            // The offer to undo it says so.
            Sought::Delete { .. } if arrived => return None,
            Sought::Delete { .. } | Sought::Discard { .. } | Sought::Resolve { .. } => {
                return Some(if arrived {
                    self.discussion.write.applied.into()
                } else {
                    "GitHub doesn’t have your last review change. Try it again.".into()
                });
            }
        };
        Some(if arrived {
            format!("GitHub’s answer was lost, but your {what} is there.")
        } else {
            format!("Your {what} isn’t on GitHub. It’s still here, so you can {again} it again.")
        })
    }

    /// Takes the answer to a write GitHub never confirmed, which the person
    /// may have `told`.
    fn settle_write(&mut self, arrived: bool, told: bool) {
        self.discussion.unknown = None;
        self.discussion.lookup = Lookup::Due;
        let mut missed = std::mem::take(&mut self.discussion.missed);
        if arrived {
            missed.retain(|missed| !self.is_missed(missed));
        } else if let Some(search) = self.lost_write() {
            let mut same = false;
            for missed in &mut missed {
                if missed.search.sought.is_same(&search.sought) {
                    missed.told = told;
                    // The first of several that were lost may still turn up.
                    same |= !missed.search.sought.is_moved(&search.sought);
                }
            }
            if !same {
                missed.push(Missed { search, told });
            }
        }
        self.discussion.missed = missed;
        self.discussion.sending = None;
        let asked = self.discussion.asked.take();
        // Only the draft that was sent can be on GitHub.
        match self.discussion.sent.take().filter(|_| arrived) {
            Some(cache::Sent::Composer) => self.discussion.composer = None,
            Some(cache::Sent::Summary) => {
                self.discussion.summary = text_editor::Content::new();
                self.discussion.event = ReviewEvent::Comment;
            }
            Some(cache::Sent::Comment) => {
                self.discussion.comment = text_editor::Content::new();
            }
            None => {}
        }
        if arrived && matches!(asked, Some(Sought::Review { .. })) {
            self.discussion.event = ReviewEvent::Comment;
        }
        self.discussion.confirmation = None;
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
            Some(READ_ONLY_UNTIL_ANSWERED)
        } else if self.load != LoadState::Ready {
            Some("Wait for the review to finish loading")
        } else if self.discussion.busy {
            Some(self.discussion.write.sending)
        } else if let Some(unsettled) = self.unsettled() {
            Some(unsettled)
        } else {
            None
        }
    }

    fn can_mutate_discussion(&self) -> bool {
        self.discussion_write_blocker().is_none()
    }

    /// Whether `draft` stays as it is: a write is on its way, or this is what
    /// the last one carried and nobody knows yet whether GitHub has it.
    fn holds(&self, draft: cache::Sent) -> bool {
        self.discussion.busy
            || (self.discussion.unknown.is_some() && self.discussion.sent == Some(draft))
    }

    fn can_discard_draft(&self) -> bool {
        !self.discussion.busy && self.discussion.unknown.is_none()
    }

    /// What to save before a draft goes to GitHub, and where: the drafts as
    /// they are, with the one being sent waiting for an answer. Whoever reads
    /// it before GitHub's answer replaces it, in another window or after this
    /// one died, can't send the draft again unwarned. A review too large to be
    /// saved leaves no draft for them to read.
    fn receipt(&self) -> Option<(Arc<dyn cache::Store>, cache::Snapshot)> {
        if self.files.len() > cache::MAX_CACHED_FILES {
            return None;
        }
        let cache = self.cache.clone()?;
        let mut snapshot = self.snapshot()?;
        let drafts = snapshot.drafts.as_mut()?;
        drafts.unknown = Some("GitHub hadn't answered yet.".into());
        drafts.sent = self.discussion.sent;
        drafts.sending = self.discussion.sending.clone();
        snapshot.drafts_changed = true;
        snapshot.drafts_version = Some(uuid::Uuid::new_v4().to_string());
        Some((cache, snapshot))
    }

    fn send_discussion(&mut self, authority: Authority, mutation: Mutation) -> ActionTask {
        if !self.can_mutate_discussion() {
            return ActionTask::none();
        }
        self.force_conversation = true;
        self.discussion.busy = true;
        self.discussion.submitting = matches!(mutation, Mutation::Submit { .. });
        self.discussion.sent = match &mutation {
            Mutation::OnPullRequest { .. } => Some(cache::Sent::Comment),
            Mutation::Comment { .. }
            | Mutation::FileComment { .. }
            | Mutation::Reply { .. }
            | Mutation::Edit { .. } => Some(cache::Sent::Composer),
            // An approval needs no summary.
            Mutation::Submit { request, .. } => {
                (!request.body.trim().is_empty()).then_some(cache::Sent::Summary)
            }
            Mutation::Delete { .. } | Mutation::Discard { .. } | Mutation::Resolve { .. } => None,
        };
        self.discussion.asked = Sought::besides_drafts(&mutation);
        self.discussion.sending = Some(cache::Sending {
            by: authority.context.viewer.clone(),
            at_ms: crate::live_read::now_ms(),
            undated: false,
        });
        self.discussion.sent_here = true;
        let sought = self.sought();
        // Each with whether it was sent on another line.
        let missed: Vec<(Missed, bool)> = (self.discussion.missed.iter())
            .filter(|missed| self.is_missed(missed))
            .map(|missed| {
                let moved =
                    (sought.as_ref()).is_some_and(|sought| sought.is_moved(&missed.search.sought));
                (missed.clone(), moved)
            })
            .collect();
        let receipt = self.discussion.sent.and_then(|_| self.receipt());
        if let Some((_, snapshot)) = &receipt {
            self.discussion.receipt = snapshot.drafts_version.clone();
            self.next_cache_order();
        }
        self.discussion.rewritten |= !matches!(
            mutation,
            Mutation::OnPullRequest { .. } | Mutation::Resolve { .. }
        );
        self.discussion.returns_to = self.return_after(&mutation);
        self.discussion.discarding = matches!(mutation, Mutation::Discard { .. });
        self.discussion.delete_sent = matches!(mutation, Mutation::Delete { .. });
        self.discussion.write = Write::from(&mutation);
        // A load started before this write must not install an older pending count.
        self.load_generation = self.load_generation.wrapping_add(1);
        self.refreshing = false;
        self.load_started = None;
        self.discussion.loading = false;
        self.pages.loading = false;
        let generation = self.generation;
        let api = Arc::clone(&self.api);
        let git = self.git.clone();
        let cancellation = self.cancellation.clone();
        ActionTask::perform(
            async move {
                let outcome = tokio::task::spawn_blocking(move || {
                    // Ordered here, not when it was pressed: this window
                    // saves nothing else meanwhile.
                    if let Some((cache, snapshot)) = receipt
                        && let Err(error) = cache::WriteOrder::capture()
                            .and_then(|order| cache.save(&snapshot, &order))
                    {
                        return Outcome::Unsent(error);
                    }
                    for (missed, moved) in missed {
                        let unclear = match missed.search.look(api.as_ref(), &cancellation) {
                            Found::There if !moved => return Outcome::Applied,
                            Found::There => lost_answer::ELSEWHERE.into(),
                            Found::Unclear(why) => why,
                            Found::Absent => continue,
                            // The person has looked for themselves.
                            Found::Unread(_) if missed.told => continue,
                            Found::Unread(why) => {
                                return Outcome::Refused(format!(
                                    "GitHub can’t be read to make sure this isn’t there already, so it wasn’t sent again. {why}"
                                ));
                            }
                        };
                        if !missed.told {
                            return Outcome::Unclear(unclear);
                        }
                    }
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

    fn mark_draft_cache_dirty(&mut self) {
        self.cache_dirty = true;
        self.discussion.drafts_saved = false;
    }

    fn mark_draft_text_dirty(&mut self) {
        // It must not scroll under someone who types.
        self.discussion.settling = None;
        self.drafts_dirty = true;
        self.discussion.drafts_saved = false;
    }

    pub(super) fn update_discussion(&mut self, action: Action) -> ActionTask {
        // Nothing can be saved before the pull request has loaded, so what is
        // typed until then is no draft yet.
        let action = match action {
            Action::CommentBox(action) if !self.can_write_comment() => {
                if self.load != LoadState::Ready {
                    if !self.holds(cache::Sent::Comment) {
                        self.discussion.take_up_draft();
                    }
                    self.discussion.early.perform(action);
                }
                return ActionTask::none();
            }
            action => action,
        };
        self.discussion.revision = self.discussion.revision.wrapping_add(1);
        if matches!(
            &action,
            Action::Cancel
                | Action::Undo
                | Action::Begin(_)
                | Action::BeginFile(_)
                | Action::Reply(_)
                | Action::Edit(_)
                | Action::Reanchor
                | Action::Settle { .. }
        ) {
            self.discussion.composer_revision = self.discussion.composer_revision.wrapping_add(1);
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
                if matches!(self.discussion.ahead, Some(Ahead::Reading)) {
                    // One that failed is read again once the review is here.
                    self.discussion.ahead = result.ok().map(Ahead::Read);
                    return ActionTask::none();
                }
                let ahead = self.discussion.ahead.take().is_some();
                self.discussion.loading = false;
                match result {
                    Ok(conversation) => {
                        // One asked for ahead may lack a comment that the
                        // review's own answer counts, unless nothing changed
                        // since before it was asked for. The next refresh then
                        // reads it once more.
                        self.force_conversation = ahead
                            && self.discussion.ahead_of.as_ref().is_none_or(|before| {
                                self.loaded_snapshot
                                    .as_ref()
                                    .and_then(|loaded| loaded.discussion_stamp.as_ref())
                                    != Some(before)
                            });
                        self.discussion.rewritten = false;
                        if let Some(error) = &mut self.discussion.submit_error
                            && error.starts_with(UNREAD)
                        {
                            *error = "Nothing was submitted. Your pending comments have been read again: check them here, then submit again.".into();
                        }
                        let truncated = conversation.threads_truncated
                            || conversation.threads.iter().any(|thread| thread.truncated);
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
                        self.discussion.read_as = (conversation.viewer.clone()).or_else(|| {
                            (self.context.as_ref()).map(|context| context.viewer.clone())
                        });
                        self.discussion.conversation = Some(conversation);
                        self.place_threads();
                        let changed = (self.discussion.composer.as_ref())
                            .filter(|composer| composer.outdated)
                            .and_then(|composer| match &composer.destination {
                                Destination::Edit(id) => self.comment(id),
                                _ => None,
                            })
                            .map(|(thread, comment)| (thread.id.clone(), comment.body.clone()));
                        if let (Some(composer), Some((thread, body))) =
                            (&mut self.discussion.composer, changed)
                        {
                            composer.original = Some(body);
                            composer.outdated = false;
                            // A resolved one hides what there is to read.
                            self.discussion.expanded.insert(thread);
                            // Else it would be refused once more after a restart.
                            self.mark_draft_cache_dirty();
                        }
                        self.effects.extend(self.discussion.returns_to.take());
                        // GitHub never said whether this one was deleted.
                        if !self.discussion.busy
                            && !truncated
                            && let Some((id, deleted)) = self.discussion.deleting.take()
                            && self.comment(&id).is_none()
                        {
                            self.discussion.cancelled.push(deleted);
                        }
                    }
                    Err(error) => {
                        self.discussion_unread(&error);
                        // Why something pressed failed is said only once;
                        // this read is owed, and says so again if it fails.
                        if self.failed_press().is_none() {
                            self.notice =
                                Some(format!("Could not load review discussion. {error}"));
                        }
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
                self.mark_draft_cache_dirty();
                self.discussion.busy = false;
                self.discussion.confirmation = None;
                let applied = outcome == Outcome::Applied;
                let commented = applied && self.discussion.sent == Some(cache::Sent::Comment);
                // A comment that wasn't posted is still there to be written.
                let returns_to = self
                    .discussion
                    .returns_to
                    .take()
                    .filter(|_| applied || self.discussion.sent != Some(cache::Sent::Composer));
                if let Some(saved) = self.discussion.receipt.take()
                    && !matches!(outcome, Outcome::Unsent(_))
                {
                    self.discussion.cache_version = Some(saved);
                    self.discussion.cache_text = self.discussion.composer_text();
                    self.discussion.saving.clear();
                }
                let writing = (
                    self.discussion.review_open,
                    self.discussion.composer.is_some(),
                );
                let opener = self.writing_opener();
                // Why it wasn't sent shows above the diff, which gets lower.
                self.discussion.lowered = self.discussion.sent == Some(cache::Sent::Composer)
                    && !matches!(outcome, Outcome::Applied);
                match outcome {
                    Outcome::Applied => {
                        let mut missed = std::mem::take(&mut self.discussion.missed);
                        missed.retain(|missed| !self.is_missed(missed));
                        self.discussion.missed = missed;
                        if self.discussion.sent == Some(cache::Sent::Composer) {
                            self.discussion.composer = None;
                        }
                        // Discarding is a detour, wherever it started; the
                        // composer it leads back to is under the popover.
                        if self.discussion.discarding {
                            self.discussion.review_open = false;
                        }
                        if self.discussion.sent == Some(cache::Sent::Comment) {
                            self.discussion.comment = text_editor::Content::new();
                        }
                        self.notice = if self.discussion.submitting {
                            self.discussion.summary = text_editor::Content::new();
                            self.discussion.event = ReviewEvent::Comment;
                            self.discussion.review_open = false;
                            Some("Review submitted to GitHub.".into())
                        } else if self.discussion.delete_sent
                            && let Some((_, deleted)) = self.discussion.deleting.take()
                        {
                            // The offer to undo it says so.
                            self.discussion.cancelled.push(deleted);
                            None
                        } else {
                            Some(self.discussion.write.applied.into())
                        };
                    }
                    // A refused submission is reported where it was made; the
                    // pane's notice would sit underneath the open popover.
                    Outcome::Declined(message) if self.discussion.submitting => {
                        self.discussion.submit_error =
                            Some(format!("GitHub didn’t accept the review. {message}"))
                    }
                    Outcome::Refused(message) | Outcome::Unsent(message)
                        if self.discussion.submitting =>
                    {
                        self.discussion.submit_error = Some(format!("Not sent. {message}"))
                    }
                    // Beside what was written, which is still there.
                    Outcome::Refused(message)
                    | Outcome::Declined(message)
                    | Outcome::Unsent(message)
                        if self.discussion.sent == Some(cache::Sent::Comment) =>
                    {
                        self.discussion.comment_error = Some(format!("Not posted. {message}"))
                    }
                    // Out from under the popover, where its notice shows.
                    Outcome::Refused(message)
                    | Outcome::Declined(message)
                    | Outcome::Unsent(message) => {
                        // What wasn't sent is there to send again, but a
                        // button it was sent with lost the keyboard.
                        if self.discussion.sent == Some(cache::Sent::Composer)
                            && let Some(composer) = &mut self.discussion.composer
                        {
                            composer.preview = false;
                            let composer = self.question_ids.composer.clone();
                            self.effects.push(Effect::CatchKeyboard(Some(composer)));
                        }
                        if self.discussion.discarding {
                            self.discussion.review_open = false;
                        }
                        if self.discussion.delete_sent {
                            self.discussion.deleting = None;
                        }
                        if message == discussion::CHANGED_ELSEWHERE
                            && let Some(composer) = &mut self.discussion.composer
                        {
                            composer.outdated = true;
                        }
                        self.notice = Some(message)
                    }
                    // Every review write is blocked until GitHub says what
                    // became of it, and the pane's notice slot says so.
                    Outcome::Unknown(message) => {
                        self.discussion.review_open = false;
                        self.discussion.unknown = Some(message);
                        self.discussion.lookup = Lookup::Due;
                    }
                    // What is asked about is the one sent before.
                    Outcome::Unclear(why) => {
                        self.discussion.review_open = false;
                        self.discussion.unknown = Some(why.clone());
                        self.discussion.lookup = Lookup::Unclear(why);
                        let missed = (self.discussion.missed.iter())
                            .find(|missed| !missed.told && self.is_missed(missed));
                        self.discussion.sending =
                            missed.map(|missed| missed.search.sending.clone());
                        self.mark_draft_cache_dirty();
                    }
                }
                if writing
                    != (
                        self.discussion.review_open,
                        self.discussion.composer.is_some(),
                    )
                {
                    self.effects.push(Effect::ReturnKeyboard(opener));
                } else if self.discussion.submitting && self.discussion.review_open {
                    // The question it was confirmed in is answered.
                    let submit = self.question_ids.submit.clone();
                    self.effects.push(Effect::CatchKeyboard(Some(submit)));
                }
                // The review is read again once this is settled.
                if self.discussion.unknown.is_some() {
                    self.effects.extend(returns_to);
                    return self.look_for_lost_write();
                }
                let shown = if commented {
                    self.follow_comment()
                } else {
                    ActionTask::none()
                };
                if self.target.as_ref().is_some_and(|target| {
                    self.api
                        .polling_ready(&target.repository.authority(), applied)
                }) {
                    self.refreshing = true;
                    let load = self.start_load();
                    self.notice_survives_load = Some(self.load_generation);
                    self.discussion.returns_to = returns_to;
                    return ActionTask::batch([shown, load]);
                }
                if applied && self.target.is_some() {
                    self.arm_review_catch_up(Instant::now());
                }
                // No read follows to give it back.
                self.effects.extend(returns_to);
                self.refreshing = false;
                self.load_started = None;
                return shown;
            }
            Action::Found { generation, found } => {
                if generation != self.generation || self.discussion.lookup != Lookup::Looking {
                    return ActionTask::none();
                }
                let arrived = match found {
                    Found::There => true,
                    Found::Absent => false,
                    Found::Unclear(why) => {
                        self.discussion.lookup = Lookup::Unclear(why);
                        return ActionTask::none();
                    }
                    Found::Unread(why) => {
                        self.discussion.lookup = Lookup::Unread(why);
                        return ActionTask::none();
                    }
                };
                self.mark_draft_cache_dirty();
                let commented = arrived && self.discussion.sent == Some(cache::Sent::Comment);
                let opener = self.writing_opener();
                let said = self.said_of_write(arrived);
                let writing = self.discussion.composer.is_some();
                self.settle_write(arrived, false);
                // Nobody pressed anything, so nothing is gone to.
                let returns_to = (writing && self.discussion.composer.is_none())
                    .then_some(Effect::CatchKeyboard(opener));
                let shown = if commented {
                    self.follow_comment()
                } else {
                    ActionTask::none()
                };
                let load = self.refresh();
                if self.is_reading() {
                    self.discussion.returns_to = returns_to;
                } else {
                    self.effects.extend(returns_to);
                }
                if said.is_some() {
                    self.notice = said;
                    self.notice_survives_load = Some(self.load_generation);
                }
                return ActionTask::batch([shown, load]);
            }
            Action::LookAgain if !self.discussion.busy && self.discussion.unknown.is_some() => {
                // The button goes while it is looked for.
                self.effects.push(Effect::ReturnKeyboard(None));
                if self.discussion.sent.is_some() || self.discussion.asked.is_some() {
                    return self.look_for_write();
                }
                // The review itself shows whatever became of it.
                let load = self.refresh();
                self.discussion.lookup = if self.is_reading() {
                    Lookup::Due
                } else {
                    Lookup::Unread((self.read_limit()).map_or_else(
                        || "Try again in a moment.".to_owned(),
                        |limit| limit.to_string(),
                    ))
                };
                return load;
            }
            Action::Settle { arrived } if !self.discussion.busy => {
                self.mark_draft_cache_dirty();
                let opener = self.writing_opener();
                let sent = self.discussion.sent;
                self.settle_write(arrived, true);
                let returns_to = (arrived && sent == Some(cache::Sent::Composer))
                    .then(|| Effect::CatchKeyboard(opener.clone()));
                let mut shown = ActionTask::none();
                // The question goes, and its answers with it. What wasn't sent
                // is there to send again.
                let back = match sent {
                    _ if self.discussion.review_open => opener,
                    Some(cache::Sent::Summary) if !arrived => {
                        Some(self.question_ids.review.clone())
                    }
                    Some(cache::Sent::Comment) => {
                        self.answer_id().cloned().or_else(|| self.open_composer())
                    }
                    Some(cache::Sent::Composer) if !arrived => {
                        let place = (self.discussion.composer.as_ref())
                            .and_then(|composer| self.place(composer));
                        shown = self.show_composer(place, None);
                        self.open_composer()
                    }
                    _ if self.discussion.composer.is_some() => {
                        if let Some(composer) = &mut self.discussion.composer {
                            composer.preview = false;
                        }
                        self.reveal_draft();
                        Some(self.question_ids.composer.clone())
                    }
                    _ => opener,
                };
                self.effects.push(Effect::ReturnKeyboard(back));
                let load = self.refresh();
                if self.is_reading() {
                    self.discussion.returns_to = returns_to;
                }
                return ActionTask::batch([shown, load]);
            }
            Action::ToggleThread(id) => {
                if !self.discussion.expanded.remove(&id) {
                    self.discussion.expanded.insert(id);
                }
            }
            Action::ShowThread(id) => self.show_thread(&id),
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
                if self.discussion.review_open {
                    return crate::ui_controls::enter_popover(
                        self.question_ids.review_popup.clone(),
                    );
                }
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
                return self.focus_composer();
            }
            // Drafting is local until it is saved, so a background refresh
            // must not swallow keystrokes. Only an in-flight write, whose
            // completion replaces the draft, holds them back.
            Action::Composer(action) if !self.holds(cache::Sent::Composer) => {
                let changed = if let Some(composer) = &mut self.discussion.composer {
                    let before = action.is_edit().then(|| composer.content.text());
                    composer.content.perform(action);
                    before.is_some_and(|before| composer.content.text() != before)
                } else {
                    false
                };
                if changed {
                    self.mark_draft_text_dirty();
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
                    self.discussion.settling = Some(Settling::new(false));
                    return self.reveal_box();
                }
            }
            Action::Summary(action) if !self.holds(cache::Sent::Summary) => {
                let before = action.is_edit().then(|| self.discussion.summary.text());
                let viewer = self.shown_viewer().map(str::to_owned);
                let discussion = &mut self.discussion;
                write_as(
                    viewer,
                    &mut discussion.summary,
                    &mut discussion.summary_by,
                    action,
                );
                if before.is_some_and(|before| self.discussion.summary.text() != before) {
                    self.mark_draft_text_dirty();
                }
            }
            Action::CommentBox(action) => {
                let before = action.is_edit().then(|| self.discussion.comment.text());
                let viewer = self.shown_viewer().map(str::to_owned);
                let discussion = &mut self.discussion;
                write_as(
                    viewer,
                    &mut discussion.comment,
                    &mut discussion.comment_by,
                    action,
                );
                if before.is_some_and(|before| self.discussion.comment.text() != before) {
                    self.mark_draft_text_dirty();
                }
            }
            Action::AskAgent => {
                if !self.discussion.asking
                    && !self.holds(cache::Sent::Comment)
                    && let Some(target) = &self.target
                {
                    self.discussion.asking = true;
                    self.effects.push(Effect::AskAgent(AgentAsk {
                        target: target.clone(),
                        text: self.discussion.comment.text(),
                    }));
                }
            }
            Action::TurnPage { forward } => return self.turn_description_page(forward),
            action @ (Action::Send
            | Action::GoOn { .. }
            | Action::BackToList
            | Action::ToggleSteward
            | Action::PutBack { .. }
            | Action::DropComment(_)) => self.triage(action),
            // What was written since stays.
            Action::HandedOver(text) => {
                self.discussion.asking = false;
                if !self.holds(cache::Sent::Comment) && text == Some(self.discussion.comment.text())
                {
                    let had_comment = !self.discussion.comment.text().is_empty();
                    self.discussion.comment = text_editor::Content::new();
                    self.discussion.comment_error = None;
                    if had_comment {
                        self.mark_draft_cache_dirty();
                    }
                }
            }
            // These write nothing on GitHub, so nothing there holds them.
            Action::AskAboutThread(id) => {
                if let Some(target) = &self.target
                    && let Some(thread) = self.thread(&id)
                {
                    let quote = quotation::discussion(thread, target);
                    self.effects.push(Effect::AskAbout(quote));
                }
            }
            Action::AskAboutChecks => {
                if let Some(quote) = self.failure_to_ask_about() {
                    self.effects.push(Effect::AskAbout(quote));
                }
            }
            // Discarding a draft sends nothing, so a refresh does not hold it.
            // A write whose outcome was lost does: the draft is what the
            // reader compares with GitHub.
            Action::Cancel if self.can_discard_draft() => {
                let in_review_popover = self.discussion.review_open;
                if !in_review_popover {
                    self.effects
                        .push(Effect::ReturnKeyboard(self.writing_opener()));
                }
                if let Some(composer) = self.discussion.composer.take() {
                    self.mark_draft_cache_dirty();
                    if self.is_written(&composer) {
                        let what = match &composer.destination {
                            Destination::Reply(_) => "Reply discarded",
                            Destination::Edit(_) => "Edit discarded",
                            Destination::Line(_) | Destination::File(_) => "Comment discarded",
                        };
                        let place = self.place(&composer);
                        let basis = self.discussion.saved_as(&composer.content.text());
                        self.discussion.cancels += 1;
                        self.discussion.cancelled.push(Cancelled {
                            basis,
                            number: self.discussion.cancels,
                            ..Cancelled::new(what, composer, place)
                        });
                    }
                }
                if in_review_popover {
                    return crate::ui_controls::return_focus(self.question_ids.summary.clone());
                }
            }
            // An answer still to come is about the comment that is open.
            Action::Undo if !self.can_discard_draft() => {}
            Action::Undo => {
                if (self.discussion.composer.as_ref())
                    .is_some_and(|composer| self.is_written(composer))
                {
                    self.notice = Some("Save or cancel the open comment first.".into());
                    return ActionTask::none();
                }
                let Some(Cancelled {
                    mut composer,
                    place,
                    basis,
                    ..
                }) = self.discussion.cancelled.pop()
                else {
                    return ActionTask::none();
                };
                self.mark_draft_cache_dirty();
                if basis.is_some() {
                    self.discussion.cache_version = basis;
                }
                if self.lost(&composer) == Some(Lost::Gone)
                    && let Some(place) = &place
                {
                    composer.destination = place.clone();
                }
                self.discussion.composer = Some(composer);
                let task = self.show_composer(place, None);
                // Undo may have left with its row, before the comment is drawn.
                let composer = Some(self.question_ids.composer.clone());
                self.effects.push(Effect::ReturnKeyboard(composer));
                return task;
            }
            Action::ShowComposer => {
                let place =
                    (self.discussion.composer.as_ref()).and_then(|composer| self.place(composer));
                return self.show_composer(place, None);
            }
            Action::ShowComposerOn(path) => return self.show_composer(None, Some(path)),
            Action::CopyComposer => {
                return self
                    .discussion
                    .composer_text()
                    .map_or_else(ActionTask::none, iced::clipboard::write);
            }
            Action::Forget => {
                if let Some(cancelled) = self.discussion.cancelled.pop() {
                    // The button leaves with the last offer.
                    let back = self
                        .open_composer()
                        .or_else(|| self.opener_of(&cancelled.composer.destination));
                    self.effects.push(Effect::ReturnKeyboard(back));
                }
            }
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
                away,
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
                    // Its lines can be found though the file changes no more.
                    Ok(anchor) if !self.lists(&anchor.path) => {
                        self.notice = Some(not_listed(&anchor.path));
                    }
                    Ok(anchor) => {
                        if let Some(composer) = &mut self.discussion.composer {
                            composer.destination = Destination::Line(anchor);
                            composer.authority.context = *context;
                            composer.authority.merge_base =
                                self.range.as_ref().map(|range| range.merge_base.clone());
                            composer.range = self.range.clone();
                            self.cache_dirty = true;
                            self.discussion.drafts_saved = false;
                            self.notice = Some(
                                "Found its line in the latest changes. Check it before posting."
                                    .into(),
                            );
                            // The person may be typing elsewhere by now, or
                            // reading a file this must not take from them.
                            if !away {
                                let place = (self.discussion.composer.as_ref())
                                    .and_then(|composer| self.place(composer));
                                self.bring_composer(place, None);
                            }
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
                self.close_unwritten_comment();
                let authority = self.authority().expect("loaded review authority");
                if let Some(composer) = &mut self.discussion.composer {
                    // What is written about one file can't become a comment
                    // on another, unless a push took its file away.
                    let gone = |path: &str| {
                        self.files
                            .iter()
                            .all(|file| file.entry.path.display() != path)
                    };
                    if matches!(&composer.destination, Destination::Line(open)
                        if open.path == anchor.path || gone(&open.path))
                        && discussion::same_identity(
                            &composer.authority.context,
                            &authority.context,
                        )
                        .is_ok()
                    {
                        composer.destination = Destination::Line(anchor);
                        composer.authority = authority;
                        composer.range = self.range.clone();
                        self.mark_draft_cache_dirty();
                        self.reveal_draft();
                        return self.focus_composer();
                    }
                    self.notice = Some("Save or cancel the open comment first.".into());
                    return ActionTask::none();
                }
                self.discussion.composer = Some(self.compose(Destination::Line(anchor), ""));
                self.mark_draft_cache_dirty();
                self.reveal_draft();
                return self.focus_composer();
            }
            Action::BeginFile(path) => {
                if self
                    .selected
                    .as_ref()
                    .is_none_or(|selected| selected.as_path().to_str() != Some(path.as_str()))
                {
                    return ActionTask::none();
                }
                self.close_unwritten_comment();
                if self.discussion.composer.is_some() {
                    self.notice = Some("Save or cancel the open comment first.".into());
                    return ActionTask::none();
                }
                self.discussion.composer = Some(self.compose(Destination::File(path), ""));
                self.mark_draft_cache_dirty();
                // File discussions sit above the first diff row.
                self.effects.push(Effect::RevealFileDiscussion);
                return self.focus_composer();
            }
            Action::Reply(id) => {
                self.close_unwritten_comment();
                if self.discussion.composer.is_some() {
                    self.notice = Some("Save or cancel the open comment first.".into());
                    return ActionTask::none();
                }
                self.discussion.expanded.insert(id.clone());
                self.discussion.composer = Some(self.compose(Destination::Reply(id), ""));
                self.mark_draft_cache_dirty();
                return self.focus_composer();
            }
            Action::Edit(id) => {
                self.close_unwritten_comment();
                if self.discussion.composer.is_some() {
                    self.notice = Some("Save or cancel the open comment first.".into());
                    return ActionTask::none();
                }
                let Some((_, comment)) =
                    (self.comment(&id)).filter(|(_, comment)| comment.viewer_did_author)
                else {
                    return ActionTask::none();
                };
                let composer = self.compose(Destination::Edit(id), &comment.body);
                self.discussion.composer = Some(composer);
                self.mark_draft_cache_dirty();
                return self.focus_composer();
            }
            Action::Composer(_)
            | Action::Preview
            | Action::Summary(_)
            | Action::HeldKey
            | Action::Cancel => {}
            Action::PostComment => {
                if self.discussion.asking || self.comment_of_another().is_some() {
                    return ActionTask::none();
                }
                let body = self.discussion.comment.text();
                if body.trim().is_empty() {
                    return ActionTask::none();
                }
                if let Some(authority) = self.authority() {
                    self.discussion.comment_error = None;
                    return self.send_discussion(authority, Mutation::OnPullRequest { body });
                }
            }
            Action::Event(event) => {
                if self.discussion.event != event {
                    self.discussion.event = event;
                    self.mark_draft_cache_dirty();
                }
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
                    self.notice = Some(moved_draft(&composer.destination).0.into());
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
                        original: composer.original.clone(),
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
                if let Destination::File(path) | Destination::Line(Anchor { path, .. }) =
                    &composer.destination
                    && !self.lists(path)
                {
                    self.notice = Some(not_listed(path));
                    return ActionTask::none();
                }
                if matches!(composer.destination, Destination::File(_)) {
                    let composer = self.discussion.composer.as_mut().unwrap();
                    composer.authority = authority;
                    composer.range = self.range.clone();
                    self.cache_dirty = true;
                    self.discussion.drafts_saved = false;
                    return self.update_discussion(Action::ShowComposer);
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
                let context = Box::new(authority.context);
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
                            away: false,
                        })
                    },
                    |action| action,
                );
            }
            Action::Delete(comment) => {
                if let Some(authority) = self.authority() {
                    self.discussion.deleting = self.redraft(&comment).map(|composer| {
                        let place = self.place(&composer);
                        let deleted = Cancelled::new("Comment deleted", composer, place);
                        (comment.clone(), deleted)
                    });
                    return self.send_discussion(authority, Mutation::Delete { comment });
                }
            }
            Action::Resolve { thread, resolved } => {
                if let Some(authority) = self.authority() {
                    // The button can't be pressed until GitHub answers, and
                    // then it does the opposite, which a second press of Enter
                    // mustn't.
                    if self.can_mutate_discussion() {
                        let heading = self.fold_id(&thread);
                        self.effects.push(Effect::ReturnKeyboard(Some(heading)));
                    }
                    return self.send_discussion(authority, Mutation::Resolve { thread, resolved });
                }
            }
            Action::PrepareSubmit => {
                if self.reading_pending() || self.summary_of_another().is_some() {
                    return ActionTask::none();
                }
                self.discussion.submit_error = None;
                if self.discussion.composer.is_some() {
                    self.notice = Some(
                        "Save or cancel the open comment before submitting your review.".into(),
                    );
                    return ActionTask::none();
                }
                if self.discussion.rewritten {
                    return self.reread_pending("Nothing was submitted, because your pending comments have to be read again first. Check them here, then submit again.".into());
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
                        commit_oid: discussion::submitted_commit(&authority.context).to_owned(),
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
                        Err(
                            Outcome::Refused(message)
                            | Outcome::Declined(message)
                            | Outcome::Unsent(message)
                            | Outcome::Unclear(message)
                            | Outcome::Unknown(message),
                        ) => {
                            return self.reread_pending(message);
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
            Action::Settle { .. }
            | Action::LookAgain
            | Action::ToggleReview
            | Action::CloseReview
            | Action::DismissReview(_)
            | Action::CancelSubmit => {}
        }
        ActionTask::none()
    }

    /// Whether what the person wrote about `target` is still to go to an
    /// agent: the page shows it, and asked for that since.
    pub fn is_asking(&self, target: &ReviewTarget) -> bool {
        self.discussion.asking
            && self.target.as_ref().is_some_and(|shown| {
                shown.repository.same_repository(&target.repository)
                    && shown.pull_request.number == target.pull_request.number
            })
    }

    /// Whether nothing is written in the comment box.
    pub fn answer_is_empty(&self) -> bool {
        self.box_content().is_empty()
    }

    /// Whether nothing worth sending is written in it.
    pub(super) fn answer_is_blank(&self) -> bool {
        self.box_content().text().trim().is_empty()
    }

    /// What the comment box shows.
    fn box_content(&self) -> &text_editor::Content<cosmic::Renderer> {
        let DiscussionState {
            comment,
            early,
            early_replaces,
            ..
        } = &self.discussion;
        if self.load == LoadState::Ready || (early.is_empty() && !early_replaces) {
            comment
        } else {
            early
        }
    }

    /// Whether what the comment box shows can go to an agent. That needs
    /// nothing GitHub has yet to answer, except where it was kept from last
    /// time: only a pull request that loaded can record that it was sent.
    pub(super) fn can_send_answer(&self) -> bool {
        !self.is_handing_over()
            && (self.can_write_comment()
                || (self.load != LoadState::Ready
                    && !self.discussion.early_replaces
                    && self.discussion.has_early_text()))
    }

    /// Says why text kept from last time doesn't go yet.
    pub(super) fn explain_unsendable(&mut self) {
        if self.load != LoadState::Ready && !self.holds(cache::Sent::Comment) {
            self.discussion.take_up_draft();
            self.discussion.comment_error =
                Some("You can send this once the pull request has loaded.".to_owned());
        }
    }

    /// Has what was typed before the pull request loaded go on from the text
    /// kept from last time, once the box can keep it.
    pub(super) fn keep_early_text(&mut self) {
        if !self.can_write_comment()
            || !(self.discussion.early_replaces || self.discussion.has_early_text())
        {
            return;
        }
        let early = std::mem::take(&mut self.discussion.early);
        let written = self.discussion.comment.text();
        if std::mem::take(&mut self.discussion.early_replaces) {
            if early.text() == written {
                self.discussion.comment = early;
                self.discussion.comment_error = None;
            } else {
                self.set_comment(early);
            }
            return;
        }
        let comment = if written.trim().is_empty() {
            early
        } else {
            let mut comment =
                text_editor::Content::with_text(&format!("{written}\n\n{}", early.text()));
            comment.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            comment
        };
        self.set_comment(comment);
    }

    pub(super) fn written_comment(&self) -> String {
        self.discussion.comment.text()
    }

    /// Whether what is in the comment box is on its way to a chat.
    pub(super) fn is_handing_over(&self) -> bool {
        self.discussion.asking
    }

    /// Whether a write to GitHub is under way, or nobody knows what became of
    /// it, which leaving the pull request has to say.
    pub(super) fn write_holds(&self) -> bool {
        self.discussion.busy || self.discussion.unknown.is_some()
    }

    /// Empties the comment box.
    pub(super) fn take_comment(&mut self) -> String {
        if self.load != LoadState::Ready {
            return std::mem::take(&mut self.discussion.early).text();
        }
        let text = self.discussion.comment.text();
        self.set_comment(text_editor::Content::new());
        text
    }

    /// Puts `text` in the comment box before what is written there, unless the
    /// box takes none now.
    pub(super) fn put_back_comment(&mut self, text: &str) -> bool {
        if !self.can_write_comment() {
            return false;
        }
        let written = self.discussion.comment.text();
        let mut comment = if written.trim().is_empty() {
            text_editor::Content::with_text(text)
        } else {
            text_editor::Content::with_text(&format!("{text}\n\n{written}"))
        };
        comment.perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
        self.set_comment(comment);
        true
    }

    fn set_comment(&mut self, comment: text_editor::Content<cosmic::Renderer>) {
        // As in [`write_as`]: what goes on from a text stays its account's.
        if is_blank(&self.discussion.comment) {
            self.discussion.comment_by = self.shown_viewer().map(str::to_owned);
        }
        self.discussion.comment = comment;
        self.discussion.comment_error = None;
        self.cache_dirty = true;
        self.discussion.drafts_saved = false;
    }

    /// What the comment box holds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn answer_text(&self) -> String {
        self.box_content().text()
    }

    /// Whether the popover that submits a review is open.
    pub(super) fn is_submitting_review(&self) -> bool {
        self.discussion.review_open
    }

    /// Whether the comment box keeps what is written there: not while what is in it is, or may
    /// have been, posted, nor before the text kept from last time is back in it.
    pub(super) fn can_write_comment(&self) -> bool {
        self.load == LoadState::Ready && !self.holds(cache::Sent::Comment)
    }

    /// The account whose pull request is on screen.
    fn shown_viewer(&self) -> Option<&str> {
        (self.context.as_ref().map(|context| &context.viewer))
            .or(self.cached_viewer.as_ref())
            .map(String::as_str)
    }

    /// The account the review summary was written as, when that isn't the one
    /// signed in, which can't submit it then.
    fn summary_of_another(&self) -> Option<&str> {
        self.another(written_by(
            &self.discussion.summary,
            &self.discussion.summary_by,
        ))
    }

    /// The same of what is in the comment box.
    fn comment_of_another(&self) -> Option<&str> {
        self.another(written_by(
            &self.discussion.comment,
            &self.discussion.comment_by,
        ))
    }

    /// What to do with a summary or comment written as `account`, which isn't
    /// the one signed in. Emptying the box ends that account's claim to it.
    fn another_wrote(&self, account: &str) -> String {
        match &self.context {
            Some(context) => format!(
                "You wrote this as {account}. Switch back to that account to send it, or cut the text and paste it back to send it as {}.",
                context.viewer
            ),
            None => written_as(account),
        }
    }

    /// `account`, unless it is the one signed in as far as is known.
    fn another<'a>(&self, account: Option<&'a str>) -> Option<&'a str> {
        let context = self.context.as_ref()?;
        account.filter(|account| *account != context.viewer)
    }

    /// One place to answer the pull request from, whether GitHub or an agent
    /// is to have what is written.
    pub(super) fn comment_box(
        &self,
        id: widget::Id,
        answering: Answering<'_>,
    ) -> Option<Element<'_, super::Action>> {
        let target = self.target.as_ref()?;
        // What was typed there while going through a list stays within reach
        // where the pull request then can't be loaded.
        let early = self.load != LoadState::Ready && self.discussion.has_early_text();
        let ask = (!self.holds(cache::Sent::Comment) && !self.discussion.asking && !early)
            .then_some(Action::AskAgent);
        let content = if answering.list.is_some() || early {
            self.box_content()
        } else {
            &self.discussion.comment
        };
        let selected = content.selection_span().selection.is_some();
        let editor = crate::ui_controls::field::editor("Comment", content)
            .id(id)
            .placeholder(match answering.list {
                Some(_) => "Say what its agent should change, or press Enter to go on",
                None => "Write a comment, or what an agent should do",
            })
            .height(comment_box_height(content));
        let editor: Element<'_, Action> = match answering.list {
            // Nothing in going through a list waits for the pull request to
            // load: neither its keys nor what is typed.
            Some(enter_sends) => {
                self.triage_keys(editor.on_action(Action::CommentBox), enter_sends)
            }
            None => {
                let mut editor = sends(editor, ask.clone(), selected);
                if self.can_write_comment() || early {
                    editor = editor.on_action(Action::CommentBox);
                }
                editor.into()
            }
        };
        let another = self.comment_of_another();
        let written = !is_blank(&self.discussion.comment);
        let post = crate::ui_controls::button::secondary("Comment on GitHub")
            .instead(
                "Posting…",
                self.discussion.busy && self.discussion.sent == Some(cache::Sent::Comment),
            )
            .on_press_maybe(
                (written
                    && another.is_none()
                    && !self.discussion.asking
                    && self.can_mutate_discussion())
                .then_some(Action::PostComment),
            );
        let post: Element<'_, Action> = match &self.context {
            Some(_) if another.is_some() => post.into(),
            Some(_) if self.discussion.asking && self.can_mutate_discussion() => {
                crate::interaction::disabled_tooltip(post, "Wait for the agent chat to open")
            }
            Some(context) if self.can_mutate_discussion() => crate::interaction::tooltip(
                post,
                format!(
                    "Posts to {}/{} #{} as {}",
                    target.repository.owner,
                    target.repository.name,
                    target.pull_request.number,
                    context.viewer
                ),
            ),
            _ => self.read_only_reason(post),
        };
        let actions = if let Some(enter_sends) = answering.list {
            self.triage_actions(post, enter_sends)
        } else {
            let ask = crate::interaction::tooltip(
                crate::ui_controls::button::secondary("Ask an agent")
                    .instead("Opening…", self.discussion.asking)
                    .on_press_maybe(ask),
                crate::interaction::RichTip::new("Puts this in a chat, where you send it")
                    .shortcut(SEND_KEYS),
            );
            popup_actions(ask, post)
        };
        let mut rows = widget::column::with_capacity(5)
            .push_maybe(answering.kept.and_then(|kept| self.kept_comment(kept)))
            .push(editor)
            .spacing(space::S);
        if let Some(another) = another {
            rows = rows.push(warning(self.another_wrote(another)));
        }
        if let Some(error) = &self.discussion.comment_error {
            rows = rows.push(warning(error.as_str()));
        }
        let element: Element<'_, Action> = rows.push(actions).into();
        Some(element.map(|action| self.review_action(action)))
    }

    /// What failed, quoted for an agent: the logs open on the page of the
    /// checks, or else which checks they are.
    pub(super) fn failure_to_ask_about(&self) -> Option<String> {
        if !self.can_ask_about_failure() {
            return None;
        }
        let logs = (self.agents && self.is_on_checks())
            .then(|| self.logs_shown())
            .flatten();
        logs.or_else(|| {
            let target = self.target.as_ref()?;
            Some(quotation::failed_checks(self.failed_checks()?, target))
        })
    }

    /// Whether [`Self::failure_to_ask_about`] has any, without quoting it.
    pub(super) fn can_ask_about_failure(&self) -> bool {
        let on_checks = self.is_on_checks();
        !(on_checks && self.no_check_fails())
            && (self.failed_checks().is_some() || (self.agents && on_checks && self.shows_logs()))
    }

    fn is_on_checks(&self) -> bool {
        self.shows_description() && self.shown_page() == super::Page::Checks
    }

    /// GitHub accepts no new comment into a pending review of an older head.
    fn pending_on_old_head(&self) -> bool {
        self.context.as_ref().is_some_and(is_pending_on_old_head)
    }

    /// Whether the pending comments a submission would carry are still being
    /// read. A read that finds them as they were holds nothing up.
    fn reading_pending(&self) -> bool {
        let empty = PullRequestConversation::default();
        (self.refreshing || self.discussion.loading)
            && (self.discussion.rewritten
                || discussion::pending_snapshot(
                    self.discussion.conversation.as_deref().unwrap_or(&empty),
                    self.context
                        .as_ref()
                        .and_then(|context| context.pending.as_ref()),
                )
                .is_err())
    }

    /// Reads the pending comments again after a press on Submit that sent
    /// nothing, and says `why` there, or until when GitHub won't be asked.
    fn reread_pending(&mut self, why: String) -> ActionTask {
        self.discussion.submit_error = Some(match self.read_limit() {
            Some(limit) => {
                self.arm_review_catch_up(Instant::now());
                format!("{UNREAD} {limit}")
            }
            None => why,
        });
        self.reload_keeping_notice()
    }

    /// The rate limit that keeps the pull request from being read, if any.
    fn read_limit(&self) -> Option<crate::github::polling::RateLimit> {
        (self.target.as_ref())
            .and_then(|target| self.api.polling_rate_limit(&target.repository.authority()))
    }

    /// Settles what waited for a read of the discussion that failed. The
    /// keyboard is wherever the person has it by the next one. A refused
    /// submission says why its pending comments couldn't be read this time
    /// either, in place of a time that is over.
    pub(super) fn discussion_unread(&mut self, error: &str) {
        self.discussion.returns_to = None;
        if (self.discussion.submit_error.as_ref()).is_some_and(|said| said.starts_with(UNREAD)) {
            let why = (self.read_limit()).map_or_else(|| error.into(), |limit| limit.to_string());
            self.discussion.submit_error = Some(format!("{UNREAD} {why}"));
        }
    }

    pub(super) fn pending_count(&self) -> u64 {
        self.context
            .as_ref()
            .and_then(|context| context.pending.as_ref())
            .map_or(0, |pending| pending.comment_count)
    }

    /// The pull request's review entry point. Submission is disclosed on
    /// demand. It is the main action while Merge isn't, and always once
    /// comments are pending, whose count it then carries, like a forge's
    /// "Finish your review".
    pub fn review_control(&self, modal_open: bool) -> Element<'_, super::Action> {
        let pending = self.pending_count();
        let available = !modal_open && self.has_discussion_authority();
        let button = if pending > 0 {
            crate::ui_controls::button::primary("Finish review")
                .count(pending)
                .name(match pending {
                    1 => "Finish review, 1 pending comment".to_owned(),
                    count => format!("Finish review, {count} pending comments"),
                })
        } else if self.is_unsettled() && !self.merging_leads() {
            crate::ui_controls::button::primary("Review")
        } else {
            crate::ui_controls::button::secondary("Review")
        }
        .id(self.question_ids.review.clone())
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
        let element = crate::ui_controls::scrolling_popover(
            anchor,
            popup,
            widget::popover::Position::BelowEnd {
                gap: space::XS,
                room: REVIEW_POPUP_ROOM,
            },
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
                    "Submits to {}/{} #{} at {} with {comments}.{}",
                    authority.target.repository.owner,
                    authority.target.repository.name,
                    authority.target.pull_request.number,
                    reviewed_commit(&authority.context),
                    if is_pending_on_old_head(&authority.context) {
                        NEWER_COMMITS
                    } else {
                        ""
                    },
                ))
                .wrapping(iced::widget::text::Wrapping::Word)
                .into(),
            );
            if !request.body.trim().is_empty() {
                rows.push(
                    widget::container(crate::interaction::overflow_fade_y(
                        widget::scrollable(
                            widget::container(
                                design::body(request.body.as_str())
                                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
                            )
                            .padding(design::with_vertical_rail(Padding::from([
                                space::S,
                                space::M,
                            ])))
                            .width(Length::Fill),
                        )
                        .direction(iced::widget::scrollable::Direction::Vertical(
                            design::scrollbar(),
                        ))
                        .width(Length::Fill)
                        .height(Length::Shrink),
                        design::sunken,
                    ))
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
            let reading = self.reading_pending();
            // Changed, and not read since.
            let unread = self.discussion.rewritten && !reading && !self.discussion.busy;
            if let Some(context) = &self.context
                && let Some(pending) = &context.pending
            {
                rows.push(
                    design::body(format!(
                        "You have a pending review{} on {}.{}",
                        if unread {
                            String::new()
                        } else {
                            format!(" with {}", comment_count(pending.comment_count))
                        },
                        reviewed_commit(context),
                        if self.pending_on_old_head() {
                            NEWER_COMMITS
                        } else {
                            ""
                        },
                    ))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .into(),
                );
                rows.push(
                    crate::ui_controls::button::secondary("Discard pending review")
                        .id(self.question_ids.discard_in_review.clone())
                        .on_press_maybe(enabled.then_some(Action::PrepareDiscard))
                        .into(),
                );
            }
            rows.push(
                design::caption(match pending {
                    _ if reading => "Reading your pending comments…".to_owned(),
                    _ if unread => "Your pending comments changed and couldn’t be read again. Submit review tries once more.".to_owned(),
                    0 => "No pending comments. Comment on a line from the diff gutter, or on a whole file from its toolbar.".to_owned(),
                    1 => "1 pending comment will be published with this review.".to_owned(),
                    count => format!("{count} pending comments will be published with this review."),
                })
                .wrapping(iced::widget::text::Wrapping::Word)
                .into(),
            );
            let own = self.context.as_ref().is_some_and(|c| c.viewer_is_author);
            let drafting = self.discussion.composer.is_some();
            let empty_comment = self.discussion.event == ReviewEvent::Comment
                && self.discussion.summary.text().trim().is_empty()
                && pending == 0
                && !reading
                && !unread;
            let another = self.summary_of_another();
            let submit = (enabled && !drafting && !empty_comment && !reading && another.is_none())
                .then_some(Action::PrepareSubmit);
            let selected = self.discussion.summary.selection_span().selection.is_some();
            let editor =
                crate::ui_controls::field::editor("Review summary", &self.discussion.summary)
                    .id(self.question_ids.summary.clone())
                    .placeholder("Write a review summary (optional)")
                    .on_surface(crate::design::floating_fill)
                    .height(96);
            let mut editor = sends(editor, submit.clone(), selected);
            if !self.holds(cache::Sent::Summary) {
                editor = editor.on_action(Action::Summary);
            }
            rows.push(editor.into());
            if let Some(another) = another {
                rows.push(warning(self.another_wrote(another)));
            }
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
                    let selected = composer.content.selection_span().selection.is_some();
                    let mut editor =
                        crate::ui_controls::field::editor("Review comment", &composer.content)
                            .placeholder("Leave a review comment")
                            .on_surface(crate::design::floating_fill)
                            .height(100)
                            .key_binding(move |press| {
                                crate::repository_widget::text_editor::deletion(&press, selected)
                                    .or_else(|| text_editor::Binding::from_key_press(press))
                            });
                    if !self.holds(cache::Sent::Composer) {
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
                    design::caption("Save or cancel the comment you’re writing before submitting.")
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
            let mut submits = crate::ui_controls::button::primary("Submit review")
                .instead("Saving…", self.discussion.busy)
                .id(self.question_ids.submit.clone())
                .on_press_maybe(submit);
            // Said with the button, which has the keyboard after a refusal.
            if let Some(error) = &self.discussion.submit_error {
                submits = submits.description(error.as_str());
            }
            rows.push(popup_actions(
                crate::ui_controls::button::secondary("Cancel")
                    .on_press(self.review_close().dismiss()),
                crate::interaction::tooltip(
                    submits,
                    if empty_comment {
                        crate::interaction::RichTip::new(
                            "Write a summary or add a pending comment to submit a Comment review.",
                        )
                    } else {
                        crate::interaction::RichTip::new("Confirm and submit this review")
                            .shortcut(SEND_KEYS)
                    },
                ),
            ));
        }
        if let Some(error) = &self.discussion.submit_error {
            // Just above the actions, where the eye returns after submitting.
            rows.insert(
                rows.len() - 1,
                design::caption(error.as_str())
                    .live(Live::Polite)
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
        // A low window has less room than it takes.
        widget::container(crate::ui_controls::popover_scroll(
            rows,
            self.question_ids.review_scroll.clone(),
            f32::INFINITY,
            space::M,
        ))
        .id(self.question_ids.review_popup.clone())
        .width(crate::ui_controls::scrolling_width(REVIEW_POPUP_WIDTH))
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

    /// Goes to the comment being written, which is at `place`, and gives it the
    /// keyboard. In another file than the one open it isn't there until that
    /// file's changes are read, so the keyboard follows then.
    fn show_composer(&mut self, place: Option<Destination>, on: Option<RepoPath>) -> ActionTask {
        if self.discussion.composer.is_none() {
            return ActionTask::none();
        }
        self.bring_composer(place, on);
        let waits = self.discussion.focus_waits;
        let focus = self.focus_composer();
        self.discussion.focus_waits = waits;
        focus
    }

    /// Brings the comment being written, which is at `place`, on screen, on
    /// the file `on` if one is given. It gets the keyboard once the changes it
    /// is on are read, if no other control has it.
    fn bring_composer(&mut self, place: Option<Destination>, on: Option<RepoPath>) {
        let Some(composer) = &self.discussion.composer else {
            return;
        };
        let adrift = self.adrift(composer);
        let reveal = match place {
            _ if adrift => Some(Effect::RevealFileDiscussion),
            Some(Destination::File(_)) => Some(Effect::RevealFileDiscussion),
            Some(Destination::Line(anchor)) => {
                u32::try_from(anchor.line)
                    .ok()
                    .map(|line| Effect::RevealLineDiscussion {
                        side: anchor.side,
                        line,
                    })
            }
            _ => None,
        };
        let own = self
            .draft_path()
            .filter(|path| self.lists(path))
            .and_then(|path| RepoPath::parse(path).ok());
        // Any file shows a comment whose own is gone.
        let any = || match &self.selected {
            Some(selected) => Some(selected.clone()),
            None => (self.files.first())
                .filter(|_| adrift)
                .map(|file| file.entry.path.clone()),
        };
        // A file that waits to be compared opens now that it is asked for, or
        // this would scroll in the changes still on screen.
        let opens = |path: &RepoPath| self.opening_waits || self.selected.as_ref() != Some(path);
        if let Some(path) = on.or(own).or_else(any).filter(opens) {
            self.select_file(path);
        }
        self.effects.extend(reveal);
        if let Some(composer) = &mut self.discussion.composer {
            composer.preview = false;
        }
        self.keep_in_composer();
        self.discussion.focus_waits = true;
        self.discussion.focus_failed = false;
    }

    /// Settles what waited for the changes `runtime` shows, to be called when
    /// it has been updated: they may have been read by then. A comment gone to
    /// gets the keyboard, unless the reader has put it somewhere else since,
    /// and one scrolled to is so again once its height is known.
    /// While they can't be read it goes to the title of the pane `card`, and
    /// from there to the comment if a retry reads them.
    pub fn changes_read(
        &mut self,
        card: crate::model::CardId,
        runtime: &crate::repository_widget::RepositoryRuntime,
    ) -> ActionTask {
        // What kept the open file may be over, or be something else by now.
        if matches!(
            self.notice.as_deref(),
            Some(super::UNSAVED_EDITS | super::EDITS_SAVING | super::SAVE_UNCONFIRMED)
        ) {
            self.notice = super::kept_open(runtime).map(Into::into);
        }
        let room = (self.shows_selected(runtime)).then(|| runtime.comment_room());
        // A retry took its own button away, and may fail as well.
        self.discussion.focus_waits |=
            self.discussion.focus_failed && room == Some(CommentRoom::Shown);
        if self.opening_waits || runtime.shows_earlier_rows() {
            return ActionTask::none();
        }
        if self.notice.as_deref() == Some(super::viewed::STILL_READ) {
            self.notice = None;
        }
        let title = crate::workspace_widget::card_focus_id(card);
        if room == Some(CommentRoom::Failed) {
            if !std::mem::take(&mut self.discussion.focus_waits) {
                return ActionTask::none();
            }
            self.discussion.focus_failed = true;
            // Someone at the pointer isn't on the keyboard.
            return if crate::interaction::pointer_pressed_last() {
                ActionTask::none()
            } else {
                crate::interaction::focus_if_free(title)
            };
        }
        if !self.draws_discussions(runtime) {
            return ActionTask::none();
        }
        let composer = self.question_ids.composer.clone();
        let waited = std::mem::take(&mut self.discussion.focus_waits);
        let failed = std::mem::take(&mut self.discussion.focus_failed);
        let diff = runtime.diff_moves();
        if !waited && !failed {
            return self.box_measured(diff);
        }
        self.discussion.settling = Some(Settling {
            diff: Some(diff),
            ..Settling::new(true)
        });
        if failed {
            crate::workspace_widget::focus_after_loading(title, composer)
        } else {
            crate::interaction::focus_if_free(composer)
        }
    }

    /// Whether the comment gone to is still to come, and with it the keyboard,
    /// once the changes it is on are read; see [`Self::changes_read`].
    pub(super) fn awaits_composer(
        &self,
        runtime: &crate::repository_widget::RepositoryRuntime,
    ) -> bool {
        self.discussion.focus_waits
            && self.discussion.composer.is_some()
            && (self.opening_waits
                || runtime.shows_earlier_rows()
                || !self.draws_discussions(runtime))
    }

    /// Whether `runtime` has the selected file's changes, with the discussions
    /// on them.
    fn draws_discussions(&self, runtime: &crate::repository_widget::RepositoryRuntime) -> bool {
        self.shows_selected(runtime) && runtime.can_show_file_discussion()
    }

    /// Whether `runtime` is on the selected file's changes, read or not.
    fn shows_selected(&self, runtime: &crate::repository_widget::RepositoryRuntime) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|selected| runtime.selected_path() == Some(selected.as_path()))
            && self.is_current(runtime.selected_diff_basis())
    }

    /// Scrolls to all of the comment's box, or to its buttons where that is
    /// higher than the pane.
    fn reveal_box(&self) -> ActionTask {
        crate::interaction::reveal_group(
            self.question_ids.composer_box.clone(),
            self.question_ids.composer_buttons.clone(),
        )
    }

    /// Keeps the comment's box in view where it was, if a message above the
    /// diff `runtime` shows has just taken some of its height.
    pub(super) fn stays_in_view(
        &mut self,
        runtime: &crate::repository_widget::RepositoryRuntime,
    ) -> Option<ActionTask> {
        std::mem::take(&mut self.discussion.lowered).then(|| {
            crate::interaction::reveal_group_in_view(
                self.question_ids.composer_box.clone(),
                self.question_ids.composer_buttons.clone(),
                runtime.diff_height(),
            )
        })
    }

    /// Takes the comment's box as scrolled to at `since`.
    #[cfg(test)]
    pub(super) fn scrolled_to_at(&mut self, since: Instant) {
        if let Some(settling) = &mut self.discussion.settling {
            settling.since = since;
        }
    }

    /// Scrolls to the comment's box again if the `diff` has just learnt its
    /// height, unless the person has scrolled since.
    fn box_measured(&mut self, diff: DiffMoves) -> ActionTask {
        let Some(settling) = &mut self.discussion.settling else {
            return ActionTask::none();
        };
        let known = *settling.diff.get_or_insert(diff);
        let focused = settling.focused;
        let over = settling.since.elapsed() > SETTLES_WITHIN || known.by_hand != diff.by_hand;
        if known == diff && !over {
            return ActionTask::none();
        }
        self.discussion.settling = None;
        if over {
            ActionTask::none()
        } else if focused {
            crate::interaction::reveal_focused()
        } else {
            self.reveal_box()
        }
    }

    /// Moves the keyboard to the comment being written beside the code, which
    /// goes back from its preview to be written, and scrolls to it.
    fn focus_composer(&mut self) -> ActionTask {
        if let Some(composer) = &mut self.discussion.composer {
            composer.preview = false;
        }
        self.keep_in_composer();
        self.discussion.focus_waits = false;
        self.discussion.focus_failed = false;
        self.discussion.settling = Some(Settling::new(true));
        iced::widget::operation::focus(self.question_ids.composer.clone())
            .chain(crate::interaction::reveal_focused())
    }

    /// Leaves the keyboard with the comment gone to when a read of the
    /// discussion ends, unless GitHub has that comment by then, and it goes.
    fn keep_in_composer(&mut self) {
        let sending = self.discussion.busy && self.discussion.sent == Some(cache::Sent::Composer);
        if !sending {
            self.discussion.returns_to = None;
        }
    }

    /// Gives back the keyboard once GitHub has answered `mutation` and the
    /// discussion is read again. `None` where that takes no control away.
    fn return_after(&self, mutation: &Mutation) -> Option<Effect> {
        let control = match mutation {
            Mutation::Comment { .. }
            | Mutation::FileComment { .. }
            | Mutation::Reply { .. }
            | Mutation::Edit { .. } => {
                self.opener_of(&self.discussion.composer.as_ref()?.destination)
            }
            // Resolved, the discussion folds.
            Mutation::Resolve { thread, .. } => Some(self.fold_id(thread)),
            // Where the comment would be written again, which on a line is no
            // place for the keyboard while another is open.
            Mutation::Delete { .. } => {
                let (_, deleted) = self.discussion.deleting.as_ref()?;
                self.opener_of(&deleted.composer.destination)
                    .or_else(|| self.open_composer())
            }
            // The comment this was asked from moves if it is on a pending one.
            Mutation::Discard { .. } => self.writing_opener(),
            Mutation::OnPullRequest { .. } | Mutation::Submit { .. } => return None,
        };
        Some(Effect::CatchKeyboard(control))
    }

    /// Whether an answer from GitHub may give the keyboard to `control`. Someone
    /// at the pointer isn't on the keyboard, and the open review popover covers
    /// all but its own controls.
    pub(super) fn catches_keyboard(&self, control: &widget::Id) -> bool {
        !crate::interaction::pointer_pressed_last()
            && (!self.discussion.review_open || *control == self.question_ids.submit)
    }

    /// Scrolls the diff to the comment being written, if it is on the file
    /// shown or above every file. One on a line is drawn beneath it, and only
    /// near the screen, so it takes the keyboard only once its line is there.
    fn reveal_draft(&mut self) {
        let composer = self.discussion.composer.as_ref();
        if composer.is_some_and(|composer| self.adrift(composer)) {
            self.effects.push(Effect::RevealFileDiscussion);
            return;
        }
        let Some(path) = self.draft_path().filter(|path| {
            self.selected
                .as_ref()
                .is_some_and(|selected| selected.display() == *path)
        }) else {
            return;
        };
        let Some(composer) = &self.discussion.composer else {
            return;
        };
        let line = match &composer.destination {
            Destination::Line(anchor) => Some((anchor.side, anchor.line)),
            Destination::File(_) => None,
            Destination::Reply(_) | Destination::Edit(_) => {
                self.discussion.threads.get(path).and_then(|file| {
                    file.lines
                        .keys()
                        .find(|(side, line)| {
                            let line = u32::try_from(*line).ok();
                            let (old, new) = match side {
                                crate::github::ReviewDiffSide::Left => (line, None),
                                crate::github::ReviewDiffSide::Right => (None, line),
                            };
                            self.composer_on(path, old, new, false)
                        })
                        .copied()
                })
            }
        };
        // Discussions of no line are above the first.
        self.effects
            .push(line.map_or(Effect::RevealFileDiscussion, |(side, line)| {
                Effect::RevealLine { side, line }
            }));
    }

    /// The control that opened what the person is writing in: the review
    /// popover, or the comment beside the code.
    fn writing_opener(&self) -> Option<widget::Id> {
        if self.discussion.review_open {
            return Some(if self.discussion.discard_from_composer {
                self.question_ids.composer.clone()
            } else {
                self.question_ids.review.clone()
            });
        }
        self.opener_of(&self.discussion.composer.as_ref()?.destination)
    }

    /// The comment being written, if there is one.
    pub(super) fn open_composer(&self) -> Option<widget::Id> {
        let composer = self.discussion.composer.as_ref();
        composer.map(|_| self.question_ids.composer.clone())
    }

    /// The control that opens a comment at `destination`. None opens one on
    /// lines, which the diff's own keys begin.
    fn opener_of(&self, destination: &Destination) -> Option<widget::Id> {
        match destination {
            Destination::Line(_) => None,
            Destination::File(_) => Some(self.question_ids.comment_on_file.clone()),
            Destination::Reply(thread) => Some(self.reply_id(thread)),
            Destination::Edit(comment) => Some(self.edit_id(comment)),
        }
    }

    // Named after the composer's own id, which no other pane has: two may show
    // the same pull request.
    fn reply_id(&self, thread: &str) -> widget::Id {
        widget::Id::new(format!("{:?}.reply.{thread}", self.question_ids.composer))
    }

    fn edit_id(&self, comment: &str) -> widget::Id {
        widget::Id::new(format!("{:?}.edit.{comment}", self.question_ids.composer))
    }

    /// What folds `thread` and shows it again.
    fn fold_id(&self, thread: &str) -> widget::Id {
        widget::Id::new(format!("{:?}.fold.{thread}", self.question_ids.composer))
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
                "Comment on this file · Read only until GitHub answers"
            },
        )
        .id(self.question_ids.comment_on_file.clone())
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
    /// it is known, so it is shown with the pane's notices rather than inside
    /// a surface that may be closed. The person is asked only for what GitHub
    /// doesn't say.
    pub(super) fn discussion_notice(&self, modal_open: bool) -> Option<Element<'_, super::Action>> {
        self.discussion.unknown.as_ref()?;
        let what = match self.sought() {
            Some(Sought::Comment { .. } | Sought::Thread { .. }) => "your comment was posted",
            Some(Sought::Reply { .. }) => "your reply was posted",
            Some(Sought::Edit { .. }) => "your edit was saved",
            Some(Sought::Review { .. }) => "your review was submitted",
            _ => "your last review change reached GitHub",
        };
        let unread = match (&self.load, &self.discussion.lookup) {
            (_, Lookup::Unread(why)) => Some(why),
            (LoadState::Failed(why), Lookup::Due) => Some(why),
            (_, Lookup::Due) if !self.is_reading() => self.read_error.as_ref(),
            _ => None,
        };
        let said = match (unread, &self.discussion.lookup) {
            (Some(why), _) => format!(
                "GitHub can’t be read, so cagents doesn’t know whether {what}. Is it there?\n{why}"
            ),
            (None, Lookup::Unclear(why)) => {
                format!("cagents can’t tell whether {what}. {why}")
            }
            (None, _) => format!("GitHub’s answer was lost. Checking whether {what}…"),
        };
        let asks = unread.is_some() || matches!(self.discussion.lookup, Lookup::Unclear(_));
        let ready = |action| (!modal_open && !self.discussion.busy).then_some(action);
        let quiet = crate::ui_controls::button::quiet::<Action>;
        let answers = asks.then(|| {
            widget::row::with_capacity(4)
                .push(quiet("Check again").on_press_maybe(ready(Action::LookAgain)))
                .push_maybe(self.target.as_ref().map(|target| {
                    let url = target.pull_request.url.as_str().to_owned();
                    quiet("Open on GitHub").on_press_maybe(ready(Action::OpenLink(url)))
                }))
                .push(quiet("It's there").on_press_maybe(ready(Action::Settle { arrived: true })))
                .push(
                    quiet("It isn't there")
                        .on_press_maybe(ready(Action::Settle { arrived: false })),
                )
                .spacing(space::S)
                .wrap()
        });
        let class = if asks {
            design::warning_text
        } else {
            design::secondary_text
        };
        let element: Element<'_, Action> = widget::column::with_capacity(2)
            .push(
                design::caption(said)
                    .live(Live::Polite)
                    .class(cosmic::theme::Text::Custom(class))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill),
            )
            .push_maybe(answers)
            .spacing(space::XS)
            .padding(Padding::from([space::XS, list::icon_x()]))
            .into();
        Some(element.map(|action| self.review_action(action)))
    }

    /// Offers the comment last cancelled or deleted back.
    pub(super) fn cancelled_notice(&self, modal_open: bool) -> Option<Element<'_, super::Action>> {
        let cancelled = self.discussion.cancelled.last()?;
        let ready = |action| (!modal_open).then(|| self.review_action(action));
        let ways_out: Element<'_, super::Action> = widget::row::with_children(vec![
            crate::ui_controls::button::quiet("Undo")
                .on_press_maybe(ready(Action::Undo).filter(|_| self.can_discard_draft()))
                .into(),
            // The offer before this one takes its place, with the keyboard.
            crate::interaction::presses_once(
                icon_button(Icon::Close, "Dismiss").on_press_maybe(ready(Action::Forget)),
            ),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into();
        Some(Self::notice_row(
            cancelled.said.as_str().into(),
            Live::Polite,
            ways_out,
        ))
    }

    /// Where the words are that were left half written on another file. It
    /// comes and goes as files are chosen, so [`Self::file_list`] has it
    /// beneath the files; a shell that hides those shows it beneath the diff.
    /// `room` is the [`Self::draft_room`] there.
    pub fn left_draft_notice(
        &self,
        modal_open: bool,
        room: CommentRoom,
    ) -> Option<Element<'_, super::Action>> {
        let composer = self.discussion.composer.as_ref()?;
        if !self.left_draft(room) {
            return None;
        }
        let what = match composer.destination {
            Destination::Reply(_) => "Your reply",
            Destination::Edit(_) => "Your edited comment",
            Destination::Line(_) | Destination::File(_) => "Your comment",
        };
        let path = self.draft_path();
        let said = match path {
            Some(path) => {
                let name = path.rsplit('/').next().unwrap_or(path);
                format!("{what} on {name} isn’t sent yet.")
            }
            None => format!("{what} isn’t sent yet."),
        };
        let control = |label: &'static str, action: Option<Action>| {
            crate::ui_controls::button::quiet(label).on_press_maybe(
                action
                    .filter(|_| !modal_open)
                    .map(|action| self.review_action(action)),
            )
        };
        let ways_out: Element<'_, super::Action> = match self.way_to_draft(room) {
            Some(way) => control("Go to it", Some(way)).into(),
            // No file is left that can show it.
            None => widget::row::with_children(vec![
                control("Copy", Some(Action::CopyComposer)).into(),
                control("Cancel", self.can_discard_draft().then_some(Action::Cancel)).into(),
            ])
            .spacing(space::XS)
            .into(),
        };
        let row = Self::notice_row(said.into(), Live::Polite, ways_out);
        Some(match path {
            Some(path) => crate::interaction::tooltip_above(row, path),
            None => row,
        })
    }

    /// What goes to the words [`Self::left_draft`] tells of: to their own file,
    /// or for ones above every file past an open one that can't show them.
    /// `None` where no file can.
    fn way_to_draft(&self, room: CommentRoom) -> Option<Action> {
        if room != CommentRoom::Failed {
            return (!self.files.is_empty()).then_some(Action::ShowComposer);
        }
        let composer = self.discussion.composer.as_ref()?;
        let selected = self.selected.as_ref().filter(|_| self.adrift(composer))?;
        let at = self
            .files
            .iter()
            .position(|file| file.entry.path == *selected);
        let (before, after) = self.files.split_at(at.map_or(0, |at| at + 1));
        after
            .iter()
            .chain(before)
            .map(|file| &file.entry.path)
            .find(|path| *path != selected)
            .map(|path| Action::ShowComposerOn(path.clone()))
    }
}

/// The first line of `body` that says something, cut to a sentence's length.
fn first_line(body: &str) -> Option<String> {
    const LONGEST: usize = 80;
    let line = body.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut rest = line.chars();
    let mut cut: String = rest.by_ref().take(LONGEST).collect();
    if rest.next().is_some() {
        cut.push('…');
    }
    Some(cut)
}

pub(super) fn is_blank(text: &text_editor::Content<cosmic::Renderer>) -> bool {
    text.text().trim().is_empty()
}

/// Who wrote `text`, which was begun as `by`.
fn written_by<'a>(
    text: &text_editor::Content<cosmic::Renderer>,
    by: &'a Option<String>,
) -> Option<&'a str> {
    by.as_deref().filter(|_| !is_blank(text))
}

/// Edits `text`, which is `viewer`'s from its first word until it is blank
/// again.
fn write_as(
    viewer: Option<String>,
    text: &mut text_editor::Content<cosmic::Renderer>,
    by: &mut Option<String>,
    action: text_editor::Action,
) {
    let begins = is_blank(text);
    text.perform(action);
    if begins {
        *by = viewer;
    }
}

/// Why a comment on the code that was written as `account` can't be sent while
/// another is signed in. It stays that account's, whatever its text.
fn written_as(account: &str) -> String {
    format!("You wrote this as {account}. Switch back to that account to send it.")
}

/// What stands in the way of sending what is written above it.
fn warning<'a>(why: impl Into<Cow<'a, str>>) -> Element<'a, Action> {
    design::caption(why.into())
        .live(Live::Polite)
        .class(cosmic::theme::Text::Custom(design::warning_text))
        .wrapping(iced::widget::text::Wrapping::Word)
        .into()
}

/// Why a cached review's thread controls are disabled, in the words of its
/// "read only until GitHub answers" notice.
pub(crate) const READ_ONLY_UNTIL_ANSWERED: &str = "Read only until GitHub answers";
/// The height below its button that the review popover is given.
const REVIEW_POPUP_ROOM: f32 = 440.0;
const REVIEW_POPUP_WIDTH: f32 = 380.0;
/// A few lines, for an answer in a sentence or two.
const COMMENT_BOX_HEIGHT: f32 = 72.0;
/// Empty, a comment box leaves the room to what it answers.
const EMPTY_COMMENT_BOX_HEIGHT: f32 = 36.0;

pub(super) fn comment_box_height(content: &text_editor::Content) -> f32 {
    if is_blank(content) {
        EMPTY_COMMENT_BOX_HEIGHT
    } else {
        COMMENT_BOX_HEIGHT
    }
}

/// Why a comment can't be put on the latest changes.
fn not_listed(path: &str) -> String {
    format!("{path} isn’t in the latest changes. Copy your comment before you cancel it.")
}

/// Where a new comment beside `thread` goes.
fn thread_place(thread: &PullRequestReviewThread) -> Destination {
    match thread.line.filter(|&line| !thread.outdated && line > 0) {
        Some(line) => {
            let same_side = thread
                .start_side
                .is_none_or(|start_side| start_side == thread.side);
            let start_line = thread
                .start_line
                .filter(|&start| same_side && start > 0 && start <= line)
                .unwrap_or(line);
            Destination::Line(Anchor {
                path: thread.path.clone(),
                side: thread.side,
                start_line,
                line,
            })
        }
        None => Destination::File(thread.path.clone()),
    }
}

fn is_pending_on_old_head(context: &ReviewContext) -> bool {
    context
        .pending
        .as_ref()
        .is_some_and(|pending| pending.commit_oid.as_deref() != Some(context.head_oid.as_str()))
}

/// The commit `context`'s review is for, as a person reads it.
fn reviewed_commit(context: &ReviewContext) -> String {
    match &context.pending {
        Some(pending) if pending.commit_oid.is_none() => "an earlier commit".into(),
        _ => {
            let commit = discussion::submitted_commit(context);
            format!("commit {}", commit.get(..7).unwrap_or(commit))
        }
    }
}

const NEWER_COMMITS: &str = " It doesn’t cover the commits pushed since.";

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
    crate::interaction::radio(
        button::custom(content)
            .class(crate::ui_controls::control_style(false, None))
            .name(event.label())
            .description(description)
            .padding([5.0, space::S])
            .width(Length::Fill)
            .on_press(Action::Event(event)),
        selected,
    )
}

fn unavailable_text(theme: &cosmic::Theme) -> iced::widget::text::Style {
    let mut color = design::muted_color(theme);
    color.a *= 0.55;
    iced::widget::text::Style {
        color: Some(color),
        ..Default::default()
    }
}

/// The keys that do what a comment's first button does; see [`sends`].
pub(super) const SEND_KEYS: &str = if cfg!(target_os = "macos") {
    "Cmd+Enter"
} else {
    "Ctrl+Enter"
};

/// `editor`, in which [`SEND_KEYS`] ask for `action`, and do nothing while
/// there is none.
pub(super) fn sends<'a, Message: Clone + 'static>(
    editor: crate::ui_controls::field::TextEditor<'a, Message>,
    action: Option<Message>,
    selected: bool,
) -> crate::ui_controls::field::TextEditor<'a, Message> {
    editor.key_binding(move |press| {
        comment_key_binding_for(press, action.as_ref(), selected, cfg!(target_os = "macos"))
    })
}

fn comment_key_binding_for<Message: Clone>(
    press: text_editor::KeyPress,
    action: Option<&Message>,
    selected: bool,
    macos: bool,
) -> Option<text_editor::Binding<Message>> {
    use iced::keyboard::{Key, key::Named};
    if matches!(press.key, Key::Named(Named::Enter))
        && press.modifiers.command()
        && !press.modifiers.shift()
        && !press.modifiers.alt()
    {
        return Some(match action {
            Some(action) => text_editor::Binding::Custom(action.clone()),
            None => text_editor::Binding::Sequence(Vec::new()),
        });
    }
    crate::repository_widget::text_editor::deletion_for(&press, selected, macos)
        .or_else(|| text_editor::Binding::from_key_press(press))
}

/// A popover's dismissive and committing actions, the commit at the trailing
/// edge where the eye finishes reading.
pub(super) fn popup_actions<'a>(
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

    /// The file a comment was started on and not sent, which it stays with
    /// while the review shows another or its description.
    pub(super) fn draft_path(&self) -> Option<&str> {
        let holding = |holds: &dyn Fn(&PullRequestReviewThread) -> bool| {
            self.discussion
                .conversation
                .as_ref()?
                .threads
                .iter()
                .find(|thread| holds(thread))
                .map(|thread| thread.path.as_str())
        };
        match &self.discussion.composer.as_ref()?.destination {
            Destination::Line(anchor) => Some(&anchor.path),
            Destination::File(path) => Some(path),
            Destination::Reply(id) => holding(&|thread| thread.id == *id),
            Destination::Edit(id) => holding(&|thread| {
                thread
                    .comments
                    .iter()
                    .any(|comment| comment.id.as_ref() == Some(id))
            }),
        }
    }

    /// The files with a discussion or a draft in them, for the comparison that
    /// shows their lines.
    pub(crate) fn discussed_files(&self) -> crate::repository_widget::DiscussedFiles {
        crate::repository_widget::DiscussedFiles {
            paths: self
                .discussion
                .threads
                .keys()
                .map(String::as_str)
                .chain(self.draft_path())
                .map(str::to_owned)
                .collect(),
            everywhere: (self.discussion.composer.as_ref())
                .is_some_and(|composer| self.adrift(composer)),
        }
    }

    /// The line anchor of the open draft comment when it sits on the current
    /// pull request's changes rather than above every file.
    pub(crate) fn line_composer_anchor(&self) -> Option<&Anchor> {
        let composer = self.discussion.composer.as_ref()?;
        if !self.has_discussion_authority() || self.composer_stale(composer) {
            return None;
        }
        match &composer.destination {
            Destination::Line(anchor) => Some(anchor),
            Destination::File(_) | Destination::Reply(_) | Destination::Edit(_) => None,
        }
    }

    /// The comment being written, when words in it wait to be sent. One with
    /// nothing new in it has nothing to lose, and one that was sent waits for
    /// GitHub, not for the reader.
    fn written(&self) -> Option<&Composer> {
        let composer = self.discussion.composer.as_ref()?;
        let sent = self.discussion.sent == Some(cache::Sent::Composer) && !self.can_discard_draft();
        (!sent && self.is_written(composer)).then_some(composer)
    }

    /// Whether the comment being written shows in `runtime`, and if not, why.
    pub fn draft_room(&self, runtime: &crate::repository_widget::RepositoryRuntime) -> CommentRoom {
        let on_it = (self.discussion.composer.as_ref())
            .is_some_and(|composer| self.adrift(composer))
            || (self.draft_path().map(Path::new))
                .is_some_and(|path| runtime.selected_path() == Some(path));
        match runtime.comment_room() {
            CommentRoom::Shown if on_it => CommentRoom::Shown,
            // The selected file may show it, unless that is the one on screen.
            room if on_it
                && self.selected.is_some()
                && !self.opening_waits
                && !self.is_left_in(runtime) =>
            {
                room
            }
            _ => CommentRoom::Elsewhere,
        }
    }

    /// Whether the reader can still send words that aren't on screen, where
    /// there is `room` for them.
    fn left_draft(&self, room: CommentRoom) -> bool {
        room != CommentRoom::Shown
            && self.written().is_some_and(|composer| {
                self.adrift(composer) || self.draft_path().is_some_and(|path| self.lists(path))
            })
    }

    /// Whether `composer` has no place of its own in the changes any more, and
    /// so shows above every file.
    fn adrift(&self, composer: &Composer) -> bool {
        match composer.destination {
            Destination::Line(_) | Destination::File(_) => self.composer_stale(composer),
            Destination::Reply(_) | Destination::Edit(_) => self.lost(composer).is_some(),
        }
    }

    /// Why the discussion `composer` answers, or the comment it edits, has no
    /// place in the changes. `None` while it has one, and until the discussions
    /// are read.
    fn lost(&self, composer: &Composer) -> Option<Lost> {
        let conversation = self.discussion.conversation.as_ref()?;
        let (thread, unread) = match &composer.destination {
            Destination::Reply(id) => (self.thread(id), conversation.threads_truncated),
            Destination::Edit(id) => (
                self.comment(id).map(|(thread, _)| thread),
                conversation.threads_truncated
                    || conversation.threads.iter().any(|thread| thread.truncated),
            ),
            Destination::Line(_) | Destination::File(_) => return None,
        };
        if let Some(thread) = thread {
            return (self.context.is_some() && !self.lists(&thread.path)).then_some(Lost::Unlisted);
        }
        // A pending review shows to the account that is writing it only. Back
        // on that one, what the other was shown says nothing yet.
        let wrote = &composer.authority.context.viewer;
        Some(if self.written_as_another(composer) {
            Lost::OtherAccount
        } else if unread || self.discussion.read_as.as_ref() != Some(wrote) {
            Lost::Unread
        } else {
            Lost::Gone
        })
    }

    /// Whether `composer` was written with another account than the one signed
    /// in, which can't send it.
    fn written_as_another(&self, composer: &Composer) -> bool {
        (self.context.as_ref())
            .is_some_and(|context| context.viewer != composer.authority.context.viewer)
    }

    /// Why `composer` can't be sent, or shows above every file, for having
    /// `lost` its place or its account.
    fn lost_draft(&self, composer: &Composer, lost: Lost) -> String {
        let edits = matches!(composer.destination, Destination::Edit(_));
        match (lost, edits) {
            (Lost::Unlisted, _) => {
                let path = self.draft_path().unwrap_or_default();
                let first = match &composer.destination {
                    Destination::Reply(id) => self
                        .thread(id)
                        .and_then(|thread| thread.comments.first())
                        .and_then(|comment| first_line(&comment.body)),
                    _ => None,
                };
                match first {
                    Some(first) => format!(
                        "This answers “{first}” on {path}, which isn’t in the latest changes."
                    ),
                    None => format!("This is on {path}, which isn’t in the latest changes."),
                }
            }
            (Lost::Unread, true) => {
                "GitHub didn’t return the comment this edits, so your edit can’t be saved here. Copy it before you cancel it.".into()
            }
            (Lost::Unread, false) => {
                "GitHub didn’t return the discussion this answers, so it can’t be shown here."
                    .into()
            }
            (Lost::Gone, true) => {
                "This comment is gone from GitHub, so your edit can’t be saved. Copy it before you cancel it.".into()
            }
            (Lost::Gone, false) => {
                "The discussion this answers is gone from GitHub, so it can’t be sent. Copy it before you cancel it.".into()
            }
            (Lost::OtherAccount, _) => written_as(&composer.authority.context.viewer),
        }
    }

    /// Whether the pull request changes the file at `path`.
    fn lists(&self, path: &str) -> bool {
        self.files
            .iter()
            .any(|file| file.entry.path.as_path() == Path::new(path))
    }

    /// Whether a comment is open to write in on the selected file, or above it
    /// for want of a place of its own.
    pub fn writes_comment_here(&self) -> bool {
        self.discussion.composer.as_ref().is_some_and(|composer| {
            self.adrift(composer)
                || (self.draft_path().zip(self.selected.as_ref()))
                    .is_some_and(|(path, selected)| selected.as_path() == Path::new(path))
        })
    }

    /// Closes the open comment if nothing is written in it, so that it doesn't
    /// keep the reader from writing one somewhere else.
    pub(super) fn close_unwritten_comment(&mut self) {
        if (self.discussion.composer.as_ref()).is_some_and(|composer| !self.is_written(composer)) {
            drop(self.update_discussion(Action::Cancel));
        }
    }

    /// Whether a comment is being written on a line `path` had before.
    pub(super) fn writes_on_old_line_of(&self, path: &RepoPath) -> bool {
        self.discussion.composer.as_ref().is_some_and(|composer| {
            matches!(&composer.destination, Destination::Line(anchor)
                if anchor.side == crate::github::ReviewDiffSide::Left
                    && anchor.path == path.display())
        })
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
                let side = usize::from(anchor.side == crate::github::ReviewDiffSide::Right);
                anchor.path == path
                    && if leading {
                        // Above a diff without its line, as threads are.
                        bounds.is_some_and(|counts| anchor.line > counts[side] as u64)
                    } else {
                        [old, new][side].map(u64::from) == Some(anchor.line)
                    }
            }
            Destination::File(file) => leading && (file == path || self.composer_stale(composer)),
            Destination::Reply(id) => {
                self.threads_at(path, old, new, leading, bounds)
                    .any(|t| &t.id == id)
                    || (leading && self.lost(composer).is_some())
            }
            Destination::Edit(id) => {
                self.threads_at(path, old, new, leading, bounds)
                    .any(|t| t.comments.iter().any(|c| c.id.as_ref() == Some(id)))
                    || (leading && self.lost(composer).is_some())
            }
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
                    .id(self.fold_id(&thread.id))
                    .on_press(Action::ToggleThread(thread.id.clone()))
                    .into(),
            );
            if !expanded {
                continue;
            }
            for comment in &thread.comments {
                let body = self.comment_text(comment);
                let mut actions: Vec<Element<'a, Action>> = Vec::with_capacity(3);
                if comment.is_pending() {
                    actions.push(design::caption("Pending").into());
                }
                if comment.viewer_did_author
                    && let Some(id) = &comment.id
                {
                    // Waiting doesn't help where GitHub refuses, so that
                    // reason comes first.
                    let blocker = self.discussion_write_blocker();
                    let control = |id: widget::Id,
                                   icon: Icon,
                                   name: &'static str,
                                   allowed: bool,
                                   refusal: &'static str,
                                   action: Action|
                     -> Element<'a, Action> {
                        let control = crate::ui_controls::icon_button(icon, name)
                            .id(id)
                            .compact()
                            .on_press_maybe((enabled && allowed).then_some(action));
                        match (!allowed).then_some(refusal).or(blocker) {
                            Some(reason) => control.disabled_reason(reason),
                            None => control,
                        }
                        .into()
                    };
                    actions.push(control(
                        self.edit_id(id),
                        Icon::Edit,
                        if comment.is_pending() {
                            "Edit draft comment"
                        } else {
                            "Edit comment"
                        },
                        comment.viewer_can_update,
                        "GitHub doesn't allow you to edit this comment",
                        Action::Edit(id.clone()),
                    ));
                    if comment.is_pending() {
                        actions.push(control(
                            widget::Id::new(format!(
                                "{:?}.delete.{id}",
                                self.question_ids.composer
                            )),
                            Icon::Delete,
                            "Delete draft comment",
                            comment.viewer_can_delete,
                            "GitHub doesn't allow you to delete this comment",
                            Action::Delete(id.clone()),
                        ));
                    }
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
                            .id(self.reply_id(&thread.id))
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
                .push_maybe(self.agents.then(|| {
                    crate::interaction::tooltip(
                        crate::ui_controls::button::quiet("Ask about this")
                            .on_press(Action::AskAboutThread(thread.id.clone())),
                        "Puts this discussion in a chat, where you send it",
                    )
                }))
                .spacing(space::S)
                // Every one stays in reach in a narrow pane.
                .wrap()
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
            let edits_pending = matches!(&composer.destination, Destination::Edit(id)
                if self.comment(id).is_some_and(|(_, comment)| comment.is_pending()));
            let label = match &composer.destination {
                Destination::Line(anchor) if anchor.start_line != anchor.line => {
                    format!("New comment · lines {}–{}", anchor.start_line, anchor.line)
                }
                Destination::Line(anchor) => format!("New comment · line {}", anchor.line),
                Destination::File(_) => "New comment · whole file".into(),
                Destination::Reply(_) => "Reply".into(),
                Destination::Edit(_) if edits_pending => "Edit pending comment".into(),
                Destination::Edit(_) => "Edit comment".into(),
            };
            let mut card: Vec<Element<'_, Action>> = vec![design::heading(label).into()];
            let written = !composer.content.text().trim().is_empty();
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
            let copy = || {
                crate::ui_controls::button::secondary("Copy")
                    .on_press_maybe(written.then_some(Action::CopyComposer))
            };
            let other = self.written_as_another(composer);
            if stale {
                let (explanation, update) = moved_draft(&composer.destination);
                card.push(design::caption(explanation).into());
                card.push(
                    widget::row::with_children(vec![
                        crate::ui_controls::button::secondary(update)
                            .on_press_maybe((enabled && !other).then_some(Action::Reanchor))
                            .into(),
                        copy().into(),
                    ])
                    .spacing(space::S)
                    .wrap()
                    .into(),
                );
            }
            let editing = matches!(composer.destination, Destination::Edit(_));
            let lost = if other {
                Some(Lost::OtherAccount)
            } else {
                self.lost(composer)
            };
            // GitHub still takes a reply on a file that isn't changed, or to a
            // discussion it didn't return. An edit has to be known as one's own.
            let gone = match lost {
                Some(Lost::Gone | Lost::OtherAccount) => true,
                Some(Lost::Unread) => editing,
                Some(Lost::Unlisted) | None => false,
            };
            if let Some(lost) = lost {
                card.push(
                    design::caption(self.lost_draft(composer, lost))
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .into(),
                );
                if !stale {
                    card.push(copy().into());
                }
            }
            let commit = if editing || has_pending_review {
                Action::Save
            } else {
                Action::SaveNow
            };
            let commit = (enabled
                && !stale
                && !gone
                && (editing || !pending_on_old_head)
                && self.is_written(composer))
            .then_some(commit);
            if composer.preview {
                card.push(
                    crate::code_fence::view(
                        &composer.markdown,
                        crate::design::markdown_settings(
                            &cosmic::theme::active(),
                            crate::design::text_body(),
                        ),
                        &composer.fences,
                    )
                    .map(|uri| Action::OpenLink(uri.to_string())),
                );
            } else {
                let selected = composer.content.selection_span().selection.is_some();
                let editor = crate::ui_controls::field::editor("Review comment", &composer.content)
                    .id(self.question_ids.composer.clone())
                    .placeholder("Leave a review comment")
                    .height(140);
                let mut editor = sends(editor, commit.clone(), selected);
                if !self.holds(cache::Sent::Composer) {
                    editor = editor.on_action(Action::Composer);
                }
                card.push(editor.into());
            }
            if pending_on_old_head && !editing {
                card.push(
                    design::caption("Your pending review is on an older commit, so this can't be added to it. Submit or discard that review to start one on this head, or comment now.")
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .into(),
                );
                card.push(
                    crate::ui_controls::button::secondary("Discard pending review")
                        .id(self.question_ids.discard_in_composer.clone())
                        .on_press_maybe(enabled.then_some(Action::PrepareDiscard))
                        .into(),
                );
            }
            // Starting a review relabels this button; the controls beside it
            // stay put.
            let commit = crate::ui_controls::button::primary("Comment")
                .instead("Save comment", editing)
                .instead("Add to review", has_pending_review)
                .on_press_maybe(commit);
            let commit = if enabled {
                let what = match (editing, edits_pending) {
                    (true, false) => "Changes it on GitHub now",
                    (false, _) if !has_pending_review => "Posts to GitHub now",
                    _ => "Saves it in your pending review",
                };
                crate::interaction::tooltip(
                    commit,
                    crate::interaction::RichTip::new(what).shortcut(SEND_KEYS),
                )
            } else {
                self.read_only_reason(commit)
            };
            let other_way = (!editing).then(|| {
                self.read_only_reason(
                    crate::ui_controls::button::secondary("Add to review")
                        .instead("Comment now", has_pending_review)
                        .on_press_maybe((enabled && !stale && !gone && written).then_some(
                            if has_pending_review {
                                Action::SaveNow
                            } else {
                                Action::Save
                            },
                        )),
                )
            });
            card.push(crate::interaction::named_focus_group(
                self.question_ids.composer_buttons.clone(),
                widget::row::with_capacity(4)
                    .push(commit)
                    .push_maybe(other_way)
                    .extend([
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
                    // Every one stays in reach in a narrow pane.
                    .wrap(),
            ));
            rows.push(crate::interaction::named_focus_group(
                self.question_ids.composer_box.clone(),
                widget::column::with_children(card)
                    .spacing(space::S)
                    .width(Length::Fill),
            ));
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

    /// Leaves a comment sent without GitHub having confirmed it.
    pub fn unconfirm(state: &mut State) {
        state.discussion.sent = Some(cache::Sent::Comment);
        state.discussion.unknown = Some("The connection was lost.".into());
        state.discussion.lookup = Lookup::Unread("The connection was lost.".into());
    }
}

#[cfg(test)]
mod key_binding_tests {
    use super::*;
    use iced::keyboard::{Key, Modifiers, key::Named};

    fn focused(named: Named, modifiers: Modifiers) -> text_editor::KeyPress {
        text_editor::KeyPress {
            key: Key::Named(named),
            modified_key: Key::Named(named),
            physical_key: iced::keyboard::key::Physical::Unidentified(
                iced::keyboard::key::NativeCode::Unidentified,
            ),
            modifiers,
            text: None,
            status: text_editor::Status::Focused { is_hovered: false },
            repeat: false,
            composing: false,
        }
    }

    #[test]
    fn comment_boxes_wire_platform_word_and_line_deletions() {
        assert!(matches!(
            comment_key_binding_for(
                focused(Named::Backspace, Modifiers::ALT),
                Some(&Action::AskAgent),
                false,
                true,
            ),
            Some(text_editor::Binding::DeleteWordBackward)
        ));
        assert!(matches!(
            comment_key_binding_for(
                focused(Named::Backspace, Modifiers::LOGO),
                Some(&Action::AskAgent),
                false,
                true,
            ),
            Some(text_editor::Binding::DeleteLineBackward)
        ));
        assert!(matches!(
            comment_key_binding_for(
                focused(Named::Delete, Modifiers::ALT),
                Some(&Action::AskAgent),
                false,
                true,
            ),
            Some(text_editor::Binding::DeleteWordForward)
        ));
        assert!(matches!(
            comment_key_binding_for(
                focused(Named::Delete, Modifiers::LOGO),
                Some(&Action::AskAgent),
                false,
                true,
            ),
            Some(text_editor::Binding::DeleteLineForward)
        ));
        assert!(matches!(
            comment_key_binding_for(
                focused(Named::Backspace, Modifiers::ALT),
                Some(&Action::AskAgent),
                true,
                true,
            ),
            Some(text_editor::Binding::DeleteWordBackward)
        ));
        assert!(matches!(
            comment_key_binding_for(
                focused(Named::Backspace, Modifiers::CTRL),
                Some(&Action::AskAgent),
                false,
                false,
            ),
            Some(text_editor::Binding::DeleteWordBackward)
        ));
        assert!(matches!(
            comment_key_binding_for(
                focused(Named::Enter, Modifiers::COMMAND),
                Some(&Action::AskAgent),
                false,
                cfg!(target_os = "macos"),
            ),
            Some(text_editor::Binding::Custom(Action::AskAgent))
        ));
    }
}

#[cfg(test)]
pub(crate) mod tests;
