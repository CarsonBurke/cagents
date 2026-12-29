//! The chat of an automation that answers permission prompts: each message a
//! run was sent reads as the requests in it and what was done about each, by
//! the daemon's record rather than by the message's or the answer's words.
//! What was sent, and what the agent said, stay a press away in place.
//!
//! What the person writes in that chat keeps its own rows, as does every
//! message the daemon has no record of.

mod plan;

use super::*;
use crate::app::chat_reviews::{Known, Rest};
use crate::automations::prompts::{
    Outcome,
    runs::{self, Prompt, PromptRun, Stand, Waits},
};
use crate::chat::request_summary::AskForm;

/// What the reader does with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press {
    /// Shows or hides what the run was sent beneath the request at this
    /// position of it.
    Sent { fold: String, at: usize },
    /// Shows all of a long request, or its start again.
    More(String),
}

/// How many lines a request too long to show whole starts with, and the most
/// characters of them.
const START_LINES: usize = 8;
const START_CHARS: usize = 800;
/// How far past its start a request goes before it is worth folding.
const SLACK_LINES: usize = 4;
const SLACK_CHARS: usize = 200;

/// What the daemon keeps of the runs of this chat.
#[derive(Default)]
pub(super) struct Reviews {
    /// Oldest first.
    runs: Vec<Arc<PromptRun>>,
    /// Which older ones are still to be read.
    rest: Rest,
    /// Digests of the messages that may be ones a run was sent, by the item
    /// each was made of.
    digests: HashMap<String, (Arc<chat::Item>, String)>,
    /// The run each message was sent by, as an index of `runs`, by the
    /// message's item.
    sent: HashMap<String, usize>,
    /// The request each open fold shows what was sent beneath, where that
    /// isn't its first.
    beneath: HashMap<String, usize>,
    /// Whether this is the chat of an automation that answers prompts.
    expected: bool,
    /// The newest message that no longer waits for its run to be read.
    read_to: Option<String>,
    /// How the newest message a run was sent [`opening`]s.
    opening: Option<String>,
}

impl Reviews {
    fn digest(&mut self, item: &Arc<chat::Item>) -> Option<&str> {
        let text = runs::may_be_sent(item)?;
        let known = self
            .digests
            .get(&item.id)
            .is_some_and(|(of, _)| Arc::ptr_eq(of, item));
        if !known {
            let digest = match self.digests.get_mut(&item.id) {
                // The same words, published again.
                Some((of, digest)) if of.content == item.content => std::mem::take(digest),
                _ => runs::sent_digest(text),
            };
            self.digests.insert(item.id.clone(), (item.clone(), digest));
        }
        self.digests
            .get(&item.id)
            .map(|(_, digest)| digest.as_str())
    }

    /// Finds the messages among `items` that runs were sent. Runs sent the
    /// same words are told apart by when they ran.
    pub(super) fn find_sent(&mut self, items: &[Arc<chat::Item>]) {
        self.sent.clear();
        if self.runs.is_empty() {
            return;
        }
        let mut waiting: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, run) in self.runs.iter().enumerate() {
            if let Some(sent) = &run.sent {
                waiting.entry(sent.clone()).or_default().push(index);
            }
        }
        // Those of the same words, newest first.
        let mut alike: HashMap<String, Vec<&Arc<chat::Item>>> = HashMap::new();
        for item in items.iter().rev() {
            if let Some(digest) = self.digest(item)
                && waiting.contains_key(digest)
            {
                alike.entry(digest.to_owned()).or_default().push(item);
            }
        }
        for (digest, alike) in alike {
            let mut same = waiting.remove(&digest).unwrap_or_default();
            for (index, item) in alike.iter().enumerate() {
                let far = |run: usize, item: &chat::Item| {
                    let at = item.started_at.or(item.at)?;
                    Some(self.runs[run].at_ms.abs_diff(at))
                };
                let Some(nearest) = (0..same.len())
                    .rev()
                    .min_by_key(|&run| far(same[run], item))
                else {
                    break;
                };
                // With fewer runs than messages, some run is yet to be read,
                // and one that is nearer to the message before is that one's.
                let older = alike
                    .get(index + 1)
                    .filter(|_| same.len() < alike.len() - index);
                if let Some(older) = older
                    && let Some(own) = far(same[nearest], item)
                    && far(same[nearest], older).is_some_and(|other| other < own)
                {
                    continue;
                }
                self.sent.insert(item.id.clone(), same.remove(nearest));
            }
        }
        let newest = items
            .iter()
            .rev()
            .find(|item| self.sent.contains_key(&item.id));
        if let Some(text) = newest.and_then(|item| runs::may_be_sent(item)) {
            self.opening = Some(opening(text).to_owned());
        }
        if self.digests.len() > 2 * items.len() {
            let held: HashSet<&str> = items.iter().map(|item| item.id.as_str()).collect();
            self.digests.retain(|id, _| held.contains(id.as_str()));
        }
    }

    /// Whether `item` opens as what a run was sent here does. Nothing shown is
    /// read from that, only what is worth a moment's wait.
    fn opens_as_sent(&self, item: &chat::Item) -> bool {
        self.opening.is_some() && runs::may_be_sent(item).map(opening) == self.opening.as_deref()
    }

    /// Whether `incoming` starts a group of its own after the message
    /// `typed`, which nothing followed: one of them was sent by a run.
    pub(super) fn separates(&self, typed: &chat::Item, incoming: &chat::Item) -> bool {
        chat::TranscriptPart::parse(&incoming.id).is_none()
            && [typed, incoming]
                .iter()
                .any(|item| self.sent.contains_key(&item.id) || self.opens_as_sent(item))
    }

    /// Whether nothing was read yet of a chat where runs are to be expected,
    /// so nothing tells which of its messages they were sent.
    fn unread(&self) -> bool {
        self.expected && self.rest == Rest::All && self.read_to.is_none()
    }

    /// Marks those of `turns` that wait for the record: a message that opens
    /// as those of runs do, newer than any the record was read for, with what
    /// followed it. Nothing else the person might have written waits, but for
    /// the moment until a chat's record is first read.
    fn mark_awaited(&self, turns: &mut [turn::Turn], items: &[Arc<chat::Item>]) {
        let unread = self.unread();
        if self.opening.is_none() && !unread {
            return;
        }
        let read = self
            .read_to
            .as_ref()
            .and_then(|id| items.iter().rposition(|item| item.id == *id));
        let waits = |&index: &usize| {
            read.is_none_or(|read| index > read)
                && items.get(index).is_some_and(|item| {
                    !self.sent.contains_key(&item.id)
                        && (self.opens_as_sent(item) || unread && runs::may_be_sent(item).is_some())
                })
        };
        let mut awaited = false;
        for turn in turns {
            if !turn.prompt.is_empty() {
                awaited = turn.prompt.iter().any(waits);
            }
            turn.awaited = awaited;
        }
    }
}

/// How much of a message tells that it opens as another does.
const OPENING_CHARS: usize = 24;

fn opening(text: &str) -> &str {
    let text = text.trim_start();
    text.char_indices()
        .nth(OPENING_CHARS)
        .map_or(text, |(end, _)| &text[..end])
}

/// The newest of `items` that a run may have been sent.
fn newest_sent(items: &[Arc<chat::Item>]) -> Option<&str> {
    items
        .iter()
        .rev()
        .find(|item| runs::may_be_sent(item).is_some())
        .map(|item| item.id.as_str())
}

impl Runtime {
    /// The runs here that may differ from the daemon's, or are yet to be read.
    pub(in crate::app) fn runs_known(&self) -> Known {
        Known::of(
            self.reviews.runs.iter().map(|run| &**run),
            self.reviews.rest,
        )
    }

    /// The newest message in this chat that a run may have been sent.
    pub(in crate::app) fn newest_sent(&self) -> Option<&str> {
        newest_sent(&self.snapshot.items)
    }

    /// Takes this for the chat of an automation that answers prompts, whose
    /// messages show once its record was read, or soon after without it.
    pub(in crate::app) fn expect_runs(&mut self) {
        if !std::mem::replace(&mut self.reviews.expected, true)
            && self.reviews.unread()
            && !self.turns.is_empty()
        {
            self.regroup();
        }
    }

    /// Keeps `gone`, runs the daemon no longer has, as they were last known,
    /// with nothing more due of them.
    pub(in crate::app) fn forget_runs(&mut self, gone: &[uuid::Uuid]) {
        let mut changed = false;
        for run in &mut self.reviews.runs {
            if gone.contains(&run.firing) {
                let mut kept = PromptRun::clone(run);
                kept.forget();
                if kept != **run {
                    *run = Arc::new(kept);
                    changed = true;
                }
            }
        }
        if changed {
            self.regroup();
        }
    }

    /// Shows `read`, runs of this chat, in place of the messages they were
    /// sent, beside those read before. `rest` says which are still to be read,
    /// where this was some of them. Once `newest`, a message here, is given,
    /// no message up to it waits for its run any longer.
    pub(in crate::app) fn show_runs(
        &mut self,
        read: Vec<PromptRun>,
        rest: Option<Rest>,
        newest: Option<String>,
    ) {
        let mut changed = (newest.is_some() || rest.is_some() && self.reviews.unread())
            && self.turns.iter().any(|turn| turn.awaited);
        if newest.is_some() {
            self.reviews.read_to = newest;
        }
        if let Some(rest) = rest {
            self.reviews.rest = rest;
        }
        for run in read {
            let known = self
                .reviews
                .runs
                .iter()
                .rposition(|known| known.firing == run.firing);
            match known {
                Some(at) if *self.reviews.runs[at] == run => continue,
                Some(at) => self.reviews.runs[at] = Arc::new(run),
                None => self.reviews.runs.push(Arc::new(run)),
            }
            changed = true;
        }
        if changed {
            self.reviews.runs.sort_by_key(|run| run.place());
            self.regroup();
        }
    }

    /// Marks those of `turns`, grouped from `items`, that a run was sent and
    /// what followed it, up to the next message.
    pub(super) fn mark_reviews(&mut self, turns: &mut [turn::Turn], items: &[Arc<chat::Item>]) {
        self.reviews.mark_awaited(turns, items);
        if self.reviews.sent.is_empty() {
            return;
        }
        let calendar = crate::ui_controls::Calendar::now();
        let mut under: Option<turn::Review> = None;
        for turn in turns {
            let sent = turn
                .prompt
                .iter()
                .find_map(|&index| Some((index, *self.reviews.sent.get(&items.get(index)?.id)?)));
            let review = match sent {
                Some((message, run)) => {
                    // A message too long for one item goes on in parts.
                    let parts = turn.prompt.iter().copied().filter(|&index| {
                        index == message
                            || index > message
                                && items.get(index).is_some_and(|item| {
                                    chat::TranscriptPart::parse(&item.id).is_some()
                                })
                    });
                    let run = &self.reviews.runs[run];
                    let recent =
                        crate::ui_controls::recorded_ms(run.at_ms).map(|at| calendar.recent(at));
                    self.stamps_change_at = sooner(
                        self.stamps_change_at,
                        recent.as_ref().and_then(|recent| recent.changes),
                    );
                    turn::Review {
                        message: parts.collect(),
                        when: recent.map(|recent| recent.text).unwrap_or_default(),
                        run: run.clone(),
                    }
                }
                None if turn.prompt.is_empty() => match &under {
                    Some(review) => turn::Review {
                        message: Vec::new(),
                        ..review.clone()
                    },
                    None => continue,
                },
                None => {
                    under = None;
                    continue;
                }
            };
            turn.fold = Some(turn::Fold::sent(&review));
            under = Some(review.clone());
            turn.review = Some(review);
        }
    }

    /// Reads when each run was again, and when the soonest of them next
    /// reads differently.
    pub(super) fn relabel_reviews(
        &mut self,
        calendar: &crate::ui_controls::Calendar,
    ) -> Option<jiff::Timestamp> {
        let mut changes = None;
        let mut turned = Vec::new();
        for (index, turn) in self.turns.iter().enumerate() {
            let Some(review) = &turn.review else { continue };
            let Some(at) = crate::ui_controls::recorded_ms(review.run.at_ms) else {
                continue;
            };
            let recent = calendar.recent(at);
            changes = sooner(changes, recent.changes);
            if recent.text != review.when {
                turned.push((index, recent.text));
            }
        }
        if !turned.is_empty() {
            let turns = self.turns.edit();
            for (index, when) in turned {
                if let Some(review) = &mut turns[index].review {
                    review.when = when;
                }
            }
        }
        changes
    }

    /// Whether the newest exchange says that a request is being decided.
    pub(super) fn deciding_shown(&self) -> bool {
        self.turns
            .last()
            .and_then(|turn| turn.review.as_ref())
            .is_some_and(|review| {
                let mut prompts = review.run.prompts.iter();
                prompts.any(|prompt| prompt.stand == Stand::Deciding)
            })
    }

    /// The request of `turn` beneath which what the run was sent is open.
    pub(super) fn sent_beneath(&self, turn: &turn::Turn) -> Option<usize> {
        let review = turn.review.as_ref()?;
        let fold = turn.fold.as_ref().filter(|fold| self.fold_open(fold))?;
        let at = self.reviews.beneath.get(&fold.key).copied();
        Some(
            at.unwrap_or(0)
                .min(review.run.prompts.len().saturating_sub(1)),
        )
    }

    pub(super) fn press_request(&mut self, press: Press) {
        match press {
            Press::Sent { fold, at } => {
                let Some(turn) = self
                    .turns
                    .iter()
                    .find(|turn| turn.fold.as_ref().is_some_and(|held| held.key == fold))
                else {
                    return;
                };
                let opens = self.sent_beneath(turn) != Some(at);
                if opens && let Some(review) = &turn.review {
                    self.scroll_memory.hold(&review.request_key(at));
                }
                self.reviews.beneath.insert(fold.clone(), at);
                self.set_fold(&fold, opens);
            }
            Press::More(key) => {
                let Some(turn) = self.turns.iter().find(|turn| {
                    turn.review.as_ref().is_some_and(|review| {
                        (0..review.run.prompts.len()).any(|at| review.request_key(at) == key)
                    })
                }) else {
                    return;
                };
                let turn = turn.key.clone();
                let opens = self.opened.get(&key) != Some(&true);
                if opens {
                    self.scroll_memory.hold(&key);
                }
                self.ensure_disclosure_synced();
                self.opened.edit().insert(key, opens);
                self.note_disclosure_turn(turn);
            }
        }
    }

    /// Whether the request at `at` shows all of a text that folds.
    pub(super) fn whole_request(&self, review: &turn::Review, at: usize) -> bool {
        self.opened.get(&review.request_key(at)) == Some(&true)
    }

    /// About how tall the row of the request at `at` is before it is drawn.
    pub(super) fn request_estimate(&self, turn: &turn::Turn, at: usize, width: f32) -> f32 {
        let Some((review, prompt)) = turn
            .review
            .as_ref()
            .and_then(|review| Some((review, review.run.prompts.get(at)?)))
        else {
            return 0.0;
        };
        let start = start_of(&prompt.asked.text);
        let folds = start.is_some();
        let text = match start {
            Some(start) if !self.whole_request(review, at) => start,
            _ => &prompt.asked.text,
        };
        let per_line = (width / (design::text_body() * 0.6)).max(20.0);
        let lines: f32 = text
            .lines()
            .map(|line| (line.chars().count() as f32 / per_line).ceil().max(1.0))
            .sum();
        let more = usize::from(folds) + usize::from(!prompt.asked.besides.is_empty());
        (lines.max(1.0) + more as f32) * design::line_body()
            + 2.0 * step::GAP_M
            + 3.0 * view::timeline_row()
            + 2.0 * step::GAP_S
            + step::GAP_XS
    }

    /// One request: which chat asked and when, what it asked for in a card of
    /// its own, and what was done about it.
    pub(super) fn request_row(&self, turn: &turn::Turn, at: usize) -> Element<'static, Message> {
        let Some((review, prompt)) = turn
            .review
            .as_ref()
            .and_then(|review| Some((review, review.run.prompts.get(at)?)))
        else {
            return widget::Space::new().into();
        };
        let open = self.sent_beneath(turn) == Some(at);
        widget::column::with_children(vec![
            widget::column::with_children(vec![
                self.asked_by(review, prompt),
                self.asked_for(review, at, prompt),
            ])
            .spacing(step::GAP_S)
            .into(),
            widget::column::with_children(vec![
                self.came_of(prompt),
                self.what_was_sent(turn, at, prompt, open),
            ])
            .spacing(step::GAP_XS)
            .into(),
        ])
        .spacing(step::GAP_S)
        .width(Length::Fill)
        .into()
    }

    /// The chat that asked, which it opens, and when.
    fn asked_by(&self, review: &turn::Review, prompt: &Prompt) -> Element<'static, Message> {
        let name = asked_by(&prompt.asked);
        let open = if prompt.asked.device.is_some() {
            // Its chat is on that device.
            crate::ui_controls::FadeText::caption(name).into()
        } else {
            crate::interaction::tooltip(
                caption_control(
                    crate::ui_controls::FadeText::caption(name.clone()),
                    name,
                    "Open this chat",
                    Action::OpenSession(prompt.asked.session.to_string()),
                ),
                "Open this chat",
            )
        };
        let when = crate::ui_controls::recorded_ms(review.run.at_ms).map(|at| {
            crate::interaction::tooltip(
                design::caption(review.when.clone()).wrapping(iced::widget::text::Wrapping::None),
                crate::ui_controls::Calendar::now().full(at),
            )
        });
        widget::row::with_children(
            std::iter::once(widget::container(open).width(Length::Fill).into())
                .chain(when)
                .collect::<Vec<_>>(),
        )
        .spacing(step::GAP_M)
        .align_y(Alignment::Center)
        .into()
    }

    /// What it asked for, in the card that holds only its own words.
    fn asked_for(
        &self,
        review: &turn::Review,
        at: usize,
        prompt: &Prompt,
    ) -> Element<'static, Message> {
        let asked = &prompt.asked;
        let start = start_of(&asked.text);
        let whole = self.whole_request(review, at);
        let folds = start.is_some();
        let more = folds && !whole || asked.cut;
        let mut text = match start {
            Some(start) if !whole => format!("{start}\u{2026}"),
            _ if asked.cut => format!("{}\u{2026}", asked.text),
            _ => asked.text.clone(),
        };
        if text.trim().is_empty() {
            text = "Nothing it could say in words".to_owned();
        }
        let font = match asked.form {
            AskForm::Command | AskForm::Files => iced::Font::MONOSPACE,
            AskForm::Question | AskForm::Plan | AskForm::Other => design::chat_font(),
        };
        let drawn = (asked.form == AskForm::Plan)
            .then(|| {
                // What follows the start stands apart from the plan's markup.
                let (shown, more) = match text.strip_suffix('\u{2026}') {
                    Some(shown) if more => (shown, "\n\n\u{2026}"),
                    _ => (text.as_str(), ""),
                };
                plan::view(&format!("{shown}{more}"), self.target)
            })
            .flatten();
        let mut rows = vec![drawn.unwrap_or_else(|| {
            selectable_prose::plain(text, design::text_body(), font, self.target)
        })];
        if !asked.besides.is_empty() {
            rows.push(
                design::caption(crate::hidden_text::shown_line(&asked.besides).into_owned()).into(),
            );
        }
        if asked.cut && (whole || !folds) {
            rows.push(design::caption("The rest is in what it was sent.").into());
        }
        if folds {
            let label = if whole { "Show less" } else { "Show more" };
            rows.push(disclosure::row(
                label.to_owned(),
                label.into(),
                Icon::Chat,
                None,
                None,
                Some(whole),
                Some(Action::PressRequest(
                    self.target,
                    Press::More(review.request_key(at)),
                )),
            ));
        }
        widget::container(
            widget::column::with_children(rows)
                .spacing(step::GAP_XS)
                .width(Length::Fill),
        )
        .padding(step::GAP_M)
        .class(design::surface(
            Some(design::raised),
            [design::RADIUS_S; 4],
            true,
        ))
        .width(Length::Fill)
        .into()
    }

    /// What was done about it, and why.
    fn came_of(&self, prompt: &Prompt) -> Element<'static, Message> {
        let came = came_of(prompt);
        let theme = cosmic::theme::active();
        let mut spans =
            vec![iced::widget::text::Span::new(came.said.to_owned()).font(design::heading_font())];
        if !came.why.is_empty() {
            spans.push(
                iced::widget::text::Span::new(format!(
                    " {}",
                    crate::hidden_text::shown_line(&came.why)
                ))
                .color(design::muted_color(&theme)),
            );
        }
        let line = iced::widget::text::LineHeight::default()
            .to_absolute(design::text_transcript().into())
            .0;
        widget::row::with_children(vec![
            widget::container(crate::ui_controls::tinted_icon(
                came.icon,
                design::LEADING_ICON_SIZE,
                came.color,
            ))
            .height(line)
            .align_y(Alignment::Center)
            .into(),
            widget::container(selectable_prose::text(
                spans.into(),
                design::text_transcript().into(),
                design::chat_font(),
                self.target,
                None,
            ))
            .width(Length::Fill)
            .into(),
        ])
        .spacing(step::GAP_S)
        .into()
    }

    fn what_was_sent(
        &self,
        turn: &turn::Turn,
        at: usize,
        prompt: &Prompt,
        open: bool,
    ) -> Element<'static, Message> {
        let Some(fold) = &turn.fold else {
            return widget::Space::new().into();
        };
        let chevron = if open {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        };
        caption_control(
            widget::row::with_children(vec![
                // The chevron stands under the outcome's mark.
                widget::container(widget::icon(chevron.handle()).size(design::COMPACT_ICON_SIZE))
                    .width(f32::from(design::LEADING_ICON_SIZE))
                    .align_x(Alignment::Center)
                    .into(),
                widget::text::caption(SENT)
                    .font(design::interface_font())
                    .size(design::text_caption())
                    .line_height(iced::widget::text::LineHeight::Absolute(
                        design::line_caption().into(),
                    ))
                    .into(),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center),
            sent_name(&prompt.asked),
            if open {
                "Collapse details"
            } else {
                "Expand details"
            },
            Action::PressRequest(
                self.target,
                Press::Sent {
                    fold: fold.key.clone(),
                    at,
                },
            ),
        )
    }
}

/// What opens the message a request came in.
const SENT: &str = "What it was sent";

/// [`SENT`] as it is told from that of every other request here.
pub(super) fn sent_name(asked: &runs::Asked) -> String {
    const MOST: usize = 80;
    let line = asked.text.trim_start().lines().next().unwrap_or_default();
    let line = crate::hidden_text::shown_line(line);
    let end = line.char_indices().nth(MOST).map(|(end, _)| end);
    let start = end.map_or(line.to_string(), |end| format!("{}\u{2026}", &line[..end]));
    [SENT.to_owned(), asked_by(asked), start].join(": ")
}

/// A control among a request's captions: its words alone, muted until the
/// pointer or the keyboard is on them, so they keep to the row's left edge.
fn caption_control(
    content: impl Into<Element<'static, Message>>,
    name: String,
    description: &'static str,
    press: Action,
) -> Element<'static, Message> {
    crate::interaction::a11y_target(
        widget::button::custom(content)
            .name(name)
            .description(description)
            .class(crate::ui_controls::button::words_class())
            .padding([2, 0])
            .on_press(action(press)),
    )
}

/// The start of `text` where it is long enough to fold.
fn start_of(text: &str) -> Option<&str> {
    let by_lines = text
        .match_indices('\n')
        .nth(START_LINES - 1)
        .filter(|_| text.lines().count() > START_LINES + SLACK_LINES)
        .map(|(at, _)| at);
    let by_chars = text
        .char_indices()
        .nth(START_CHARS)
        .filter(|_| text.chars().nth(START_CHARS + SLACK_CHARS).is_some())
        .map(|(at, _)| at);
    let end = by_lines.into_iter().chain(by_chars).min()?;
    Some(text[..end].trim_end())
}

/// Which chat asked, as its request's heading says it: where it was, then
/// what it is called.
fn asked_by(asked: &runs::Asked) -> String {
    let chat = asked.chat.as_deref().unwrap_or("Untitled chat");
    [
        asked.device.as_deref(),
        asked.project.as_deref(),
        Some(chat),
    ]
    .into_iter()
    .flatten()
    .map(crate::hidden_text::shown_line)
    .collect::<Vec<_>>()
    .join(" · ")
}

/// How what came of a request reads.
pub(super) struct CameOf {
    icon: Icon,
    pub(super) color: fn(&cosmic::Theme) -> iced::Color,
    said: &'static str,
    why: String,
}

pub(super) fn came_of(prompt: &Prompt) -> CameOf {
    let muted = |icon, said, why: &str| CameOf {
        icon,
        color: design::muted_icon_color,
        said,
        why: why.to_owned(),
    };
    let decision = match &prompt.stand {
        Stand::Deciding => return muted(Icon::AgentWorking, "Being decided.", ""),
        Stand::Failed(why) => {
            return CameOf {
                icon: Icon::Error,
                color: design::destructive_color,
                said: "Failed.",
                why: if prompt.again {
                    let why = sentence(why);
                    let joined = if why.is_empty() { "" } else { " " };
                    format!("{why}{joined}It will be tried again.")
                } else {
                    sentence(why)
                },
            };
        }
        Stand::PassedOver => {
            return muted(
                Icon::Repeat,
                "Decided again.",
                "Its chat had gone on before the answer came.",
            );
        }
        Stand::GivenBack(why) => {
            let why = match sentence(why) {
                why if why.is_empty() => "Its run was stopped before it answered.".into(),
                why => why,
            };
            return muted(Icon::Repeat, "Decided again.", &why);
        }
        Stand::Unknown => return muted(Icon::Minus, "No decision was recorded.", ""),
        Stand::Forgotten => {
            return muted(Icon::Minus, "What came of it is no longer known.", "");
        }
        Stand::Decided(decision) => decision,
    };
    let why = decision.reason.trim();
    match decision.outcome {
        Outcome::Approved => muted(Icon::Check, "Allowed.", why),
        Outcome::Denied => muted(Icon::Cancel, "Denied.", why),
        Outcome::Answered => muted(Icon::Check, "Answered.", why),
        // Nothing is asked of the person once it was answered.
        Outcome::Deferred if prompt.waits != Waits::Yes => {
            muted(Icon::Question, "Left for you.", why)
        }
        Outcome::Deferred => CameOf {
            icon: Icon::Question,
            color: design::warning_color,
            said: "Left for you.",
            why: why.to_owned(),
        },
        // The record doesn't say which of them it was, nor does its reason.
        Outcome::Superseded => muted(
            Icon::Minus,
            "Settled first.",
            "You or its chat answered it before the bot did.",
        ),
        Outcome::Withdrawn => muted(Icon::Minus, "Turned off first.", why),
        Outcome::TimedOut => muted(Icon::Minus, "Timed out.", why),
        Outcome::Failed => CameOf {
            icon: Icon::Error,
            color: design::destructive_color,
            said: "Failed.",
            why: sentence(why),
        },
    }
}

/// `why` ending as a sentence does, which not every error is written as.
fn sentence(why: &str) -> String {
    let why = why.trim();
    let ended = why.is_empty() || why.ends_with(['.', '!', '?', '\u{2026}', ':', ')']);
    format!("{why}{}", if ended { "" } else { "." })
}
