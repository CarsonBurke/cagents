//! What was said on the pull request itself, its comments and the summaries
//! of its reviews, which its description's page shows beneath the description.

use std::{collections::HashSet, hash::Hasher};

use super::*;
use crate::github::{PullRequestComment, PullRequestReview};

/// How many of the latest remarks show before the older ones are asked for.
const RECENT: usize = 5;
/// The length and the lines a bot's report may have and still show whole.
const REPORT_LENGTH: usize = 280;
const REPORT_LINES: usize = 4;
/// The height to assume for a remark not drawn yet.
const ESTIMATE: f32 = 80.0;

/// The conversation as it is drawn, made ready when it is read.
#[derive(Default)]
pub(super) struct Remarks {
    /// Oldest first.
    listed: Vec<Remark>,
    /// What was posted from here since the conversation was last read.
    posted: Vec<Remark>,
    /// Whether the older ones show too.
    earlier: bool,
    /// The bots' reports that show whole.
    whole: HashSet<String>,
}

struct Remark {
    id: String,
    /// Its row's key.
    row: u64,
    author: String,
    at: String,
    /// What a review was, unless this is a comment.
    verdict: Option<Verdict>,
    text: String,
    /// How a bot's long report starts, which stands for it.
    start: Option<String>,
    /// `text`, once it shows.
    markdown: Option<Arc<[markdown::Item]>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Approved,
    AskedForChanges,
    Dismissed,
    Commented,
}

impl Verdict {
    fn icon(self) -> Icon {
        match self {
            Self::Approved => Icon::ReviewApproved,
            Self::AskedForChanges => Icon::ReviewChanges,
            Self::Dismissed => Icon::Unavailable,
            Self::Commented => Icon::Comment,
        }
    }

    /// What it was, beside its author's name.
    fn label(self) -> &'static str {
        match self {
            Self::Approved => "Approved",
            Self::AskedForChanges => "Asked for changes",
            Self::Dismissed => "Review dismissed",
            Self::Commented => "Reviewed",
        }
    }

    /// The whole of a review without a summary.
    fn line(self, author: &str) -> String {
        match self {
            Self::Approved => format!("{author} approved"),
            Self::AskedForChanges => format!("{author} asked for changes"),
            Self::Dismissed => format!("{author}’s review was dismissed"),
            Self::Commented => format!("{author} commented on the changes"),
        }
    }
}

impl Remark {
    fn new(id: String, author: String, at: String, verdict: Option<Verdict>, text: String) -> Self {
        let mut row = std::hash::DefaultHasher::new();
        row.write(id.as_bytes());
        Self {
            row: row.finish(),
            id,
            author,
            at,
            verdict,
            text,
            start: None,
            markdown: None,
        }
    }

    fn comment(comment: &PullRequestComment) -> Self {
        let author = comment.author.as_ref();
        let mut remark = Self::new(
            (comment.id.clone()).unwrap_or_else(|| comment.url.to_string()),
            author.map_or_else(|| "Deleted account".into(), |author| author.login.clone()),
            comment.created_at.clone(),
            None,
            comment.body.clone(),
        );
        let long =
            comment.body.len() > REPORT_LENGTH || comment.body.lines().count() > REPORT_LINES;
        if long && author.is_some_and(|author| author.is_bot) {
            remark.start = Some(
                crate::work::first_sentence(&comment.body).unwrap_or_else(|| "A report".into()),
            );
        }
        remark
    }

    /// `review`, unless it hasn't been given yet.
    fn review(review: &PullRequestReview) -> Option<Self> {
        let verdict = match review.state.0.as_str() {
            "PENDING" => return None,
            "APPROVED" => Verdict::Approved,
            "CHANGES_REQUESTED" => Verdict::AskedForChanges,
            "DISMISSED" => Verdict::Dismissed,
            _ => Verdict::Commented,
        };
        let mut remark = Self::comment(&review.comment);
        remark.verdict = Some(verdict);
        if let Some(at) = &review.submitted_at {
            remark.at.clone_from(at);
        }
        Some(remark)
    }

    fn is_blank(&self) -> bool {
        self.text.trim().is_empty()
    }

    fn says_nothing(&self) -> bool {
        self.verdict == Some(Verdict::Commented) && self.is_blank()
    }
}

impl Remarks {
    /// Lists what `conversation` has now.
    pub(super) fn list(&mut self, conversation: &PullRequestConversation) {
        let mut read: HashMap<String, Remark> = std::mem::take(&mut self.listed)
            .into_iter()
            .map(|remark| (remark.id.clone(), remark))
            .collect();
        let mut listed: Vec<Remark> = (conversation.comments.iter().map(Remark::comment))
            .chain(conversation.reviews.iter().filter_map(Remark::review))
            .collect();
        // GitHub writes every time alike, in UTC.
        listed.sort_by(|a, b| a.at.cmp(&b.at));
        // Each reply on a line is a review of its own there.
        listed.dedup_by(|later, earlier| {
            let same =
                later.says_nothing() && earlier.says_nothing() && later.author == earlier.author;
            if same {
                std::mem::swap(later, earlier);
            }
            same
        });
        for remark in &mut listed {
            if let Some(before) = read.remove(&remark.id)
                && before.text == remark.text
            {
                remark.markdown = before.markdown;
            }
        }
        self.listed = listed;
        // What was posted is among them now, where that part could be read.
        self.posted.retain(|posted| {
            let part = match posted.verdict {
                Some(_) => ConversationPart::Reviews,
                None => ConversationPart::Comments,
            };
            conversation.unread(part).is_some()
        });
    }

    /// How many older ones are folded into one row, or would be.
    fn older(&self) -> usize {
        // A row for one alone would save nothing.
        Some(self.listed.len().saturating_sub(RECENT))
            .filter(|older| *older > 1)
            .unwrap_or(0)
    }

    /// Parses what shows and wasn't parsed before.
    pub(super) fn parse(&mut self) {
        let hidden = if self.earlier { 0 } else { self.older() };
        for remark in self.listed[hidden..].iter_mut().chain(&mut self.posted) {
            let folded = remark.start.is_some() && !self.whole.contains(&remark.id);
            if !folded && !remark.is_blank() && remark.markdown.is_none() {
                remark.markdown = Some(crate::code_fence::parse(&remark.text));
            }
        }
    }

    pub(super) fn parsed(&self) -> impl Iterator<Item = &Arc<[markdown::Item]>> {
        (self.listed.iter().chain(&self.posted)).filter_map(|remark| remark.markdown.as_ref())
    }

    pub(super) fn toggle_earlier(&mut self) {
        self.earlier = !self.earlier;
        self.parse();
    }

    pub(super) fn toggle_report(&mut self, id: String) {
        if !self.whole.remove(&id) {
            self.whole.insert(id);
        }
        self.parse();
    }
}

/// A row of the conversation.
#[derive(Clone, Copy)]
enum Row<'a> {
    /// Shows or hides this many older ones.
    Earlier(usize),
    Remark(&'a Remark),
}

impl State {
    /// Has what was just posted show before GitHub is read again: the comment
    /// in the box, or the review `submitted`.
    pub(super) fn show_posted(&mut self, submitted: Option<SubmitReviewRequest>) {
        let (verdict, text) = if self.discussion.sent == Some(cache::Sent::Comment) {
            (None, self.discussion.comment.text())
        } else if self.discussion.submitting
            && let Some(request) = submitted
        {
            let verdict = match request.event {
                ReviewEvent::Approve => Verdict::Approved,
                ReviewEvent::RequestChanges => Verdict::AskedForChanges,
                ReviewEvent::Comment => Verdict::Commented,
            };
            (Some(verdict), request.body)
        } else {
            return;
        };
        let Some(context) = &self.context else {
            return;
        };
        let at = jiff::Timestamp::now().to_string();
        let remarks = &mut self.discussion.remarks;
        let id = format!("posted {} {at}", remarks.posted.len());
        (remarks.posted).push(Remark::new(id, context.viewer.clone(), at, verdict, text));
        remarks.parse();
        self.discussion.style_fences(self.syntax_theme);
    }

    /// What was said on the pull request itself, and what of its conversation
    /// is missing.
    pub(in crate::pull_request_review) fn conversation<'a>(
        &'a self,
    ) -> Option<Element<'a, super::super::Action>> {
        let conversation = self.discussion.conversation.as_deref();
        let remarks = &self.discussion.remarks;
        let older = remarks.older();
        let hidden = if remarks.earlier { 0 } else { older };
        let rows: Vec<Row<'a>> = (older > 0)
            .then_some(Row::Earlier(older))
            .into_iter()
            .chain((remarks.listed[hidden..].iter().chain(&remarks.posted)).map(Row::Remark))
            .collect();
        let mut parts: Vec<Element<'a, super::super::Action>> = Vec::new();
        if let Some(conversation) = conversation {
            parts.extend(conversation.unread.iter().map(|unread| {
                let what = match unread.part {
                    ConversationPart::Threads => "The discussions on the code",
                    ConversationPart::Comments => "The comments",
                    ConversationPart::Reviews => "The reviews",
                };
                design::caption(format!(
                    "{what} couldn’t be read, so some may be missing. {}",
                    unread.reason
                ))
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .wrapping(iced::widget::text::Wrapping::Word)
                .into()
            }));
            if conversation.truncated {
                parts.push(
                    self.leads_to_github(
                        "GitHub has more of this conversation than is shown here.",
                    ),
                );
            }
        }
        if !rows.is_empty() {
            let keys = rows
                .iter()
                .map(|row| match row {
                    Row::Earlier(_) => 0,
                    Row::Remark(remark) => remark.row,
                })
                .collect();
            parts.push(
                crate::ui_controls::culled_column(keys, move |index| {
                    let row = match rows[index] {
                        Row::Earlier(count) => self.earlier_row(count),
                        Row::Remark(remark) => self.remark(remark),
                    };
                    row.map(move |action| self.review_action(action))
                })
                .spacing(space::S)
                .estimate(ESTIMATE)
                .into(),
            );
        }
        (!parts.is_empty()).then(|| {
            widget::column::with_children(parts)
                .spacing(space::S)
                .into()
        })
    }

    fn earlier_row(&self, count: usize) -> Element<'_, Action> {
        let what = if self.discussion.remarks.earlier {
            "Hide"
        } else {
            "Show"
        };
        crate::ui_controls::button::quiet(format!("{what} {count} earlier"))
            .on_press(Action::ToggleEarlier)
            .into()
    }

    fn remark<'a>(&'a self, remark: &'a Remark) -> Element<'a, Action> {
        if let Some(verdict) = remark.verdict
            && remark.is_blank()
        {
            let said = design::caption(verdict.line(&remark.author))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into();
            return crate::ui_controls::timeline_note(
                verdict.icon(),
                vec![said],
                remark.at.parse().ok(),
                &crate::ui_controls::Calendar::now(),
            );
        }
        let whole = self.discussion.remarks.whole.contains(&remark.id);
        let body = match (&remark.start, &remark.markdown) {
            (Some(start), _) if !whole => design::body(start.as_str())
                .wrapping(iced::widget::text::Wrapping::Word)
                .into(),
            (_, Some(items)) => crate::code_fence::view(
                items,
                design::markdown_settings(&cosmic::theme::active(), design::TEXT_BODY),
                &self.discussion.fences,
            )
            .map(|uri| Action::OpenLink(uri.to_string())),
            _ => design::body(remark.text.as_str()).into(),
        };
        let mut beside = widget::row::with_capacity(3)
            .spacing(space::XS)
            .align_y(Alignment::Center);
        if let Some(verdict) = remark.verdict {
            beside = beside
                .push(widget::icon(verdict.icon().handle()).size(design::COMPACT_ICON_SIZE))
                .push(
                    design::caption(verdict.label()).wrapping(iced::widget::text::Wrapping::None),
                );
        }
        if remark.start.is_some() {
            beside = beside.push(
                crate::ui_controls::button::quiet("Show all")
                    .instead("Show less", whole)
                    .on_press(Action::ToggleReport(remark.id.clone())),
            );
        }
        crate::ui_controls::comment_card(&remark.author, &remark.at, body, beside.into())
    }
}
