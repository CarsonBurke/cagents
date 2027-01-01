use super::*;
use crate::chat::waiting_work::For;

impl Runtime {
    /// One exchange's rows in a virtual transcript: each prompt, the step
    /// strip and each message is a row of its own, with its own key,
    /// fingerprint, height estimate and the item anchors find and scrolling
    /// address.
    ///
    /// A row is kept between frames, and built and laid out again only when
    /// something it draws changes, which is what stops a streaming answer
    /// from paying for every exchange above it twenty times a second. Rows
    /// are kept per message rather than per exchange, so an exchange that
    /// gains a message, or whose answer streams, pays for that message alone
    /// rather than for every message the exchange already holds.
    pub(super) fn push_turn_rows<'a>(
        &'a self,
        transcript: &mut VirtualRows<'a>,
        turn: &'a turn::Turn,
        content_width: f32,
        settings: markdown::Settings,
        dark: bool,
    ) {
        self.push_turn_rows_with(transcript, turn, content_width, settings, dark, None);
    }

    /// The notices drawn in the main transcript's exchange `turn`.
    pub(super) fn turn_notices<'s>(
        &'s self,
        turn: &'s turn::Turn,
    ) -> impl Iterator<Item = &'s failure::Incident> + 's {
        self.failure_ui.incidents.iter().filter(move |incident| {
            !incident.active_recovery
                && incident.child_scope.is_none()
                && incident.anchor.as_ref() == Some(&turn.key)
        })
    }

    /// Every item a row of `turn` draws, with its slot, in drawing order.
    /// A closed strip of steps draws none of its items' text.
    pub(super) fn turn_part_items(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        steps_shown: bool,
    ) -> Vec<(usize, turn::Slot)> {
        match part {
            TurnPart::Prompt(index) => vec![(index, turn::Slot::Prose)],
            TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                vec![(turn.prose[prose].index, turn.prose[prose].slot)]
            }
            TurnPart::Gallery {
                prompt: true,
                start,
                len,
            } => turn.prompt[start..start + len]
                .iter()
                .map(|index| (*index, turn::Slot::Prose))
                .collect(),
            TurnPart::Gallery { start, len, .. } => turn.prose[start..start + len]
                .iter()
                .map(|placed| (placed.index, placed.slot))
                .collect(),
            TurnPart::AttachedFiles { start, len } => turn.prompt[start..start + len]
                .iter()
                .map(|index| (*index, turn::Slot::Prose))
                .collect(),
            TurnPart::Steps if steps_shown => {
                // A live group previewing its newest rows draws only theirs.
                let previewed = match self.strip_body(turn) {
                    step::StripBody::Preview { earlier } if !self.flat_steps(turn) => {
                        let rows = self.strip_rows(turn);
                        Some(rows.get(earlier..).unwrap_or_default().to_vec())
                    }
                    _ => None,
                };
                turn.steps
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| {
                        previewed
                            .as_ref()
                            .is_none_or(|rows| rows.contains(&step::StripRow::Step(*at)))
                    })
                    .map(|(_, placed)| placed)
                    .filter(|placed| {
                        self.snapshot
                            .items
                            .get(placed.index)
                            .is_some_and(|item| !turn::is_carded_edit(item))
                    })
                    .map(|placed| (placed.index, placed.slot))
                    .collect()
            }
            TurnPart::Edits => turn
                .steps
                .iter()
                .filter(|placed| {
                    self.snapshot
                        .items
                        .get(placed.index)
                        .is_some_and(|item| turn::is_carded_edit(item))
                })
                .map(|placed| (placed.index, placed.slot))
                .collect(),
            TurnPart::Steps | TurnPart::Worked => Vec::new(),
        }
    }

    /// The first item, in the transcript's order, that a row of `turn`
    /// draws.
    pub(super) fn turn_part_first(&self, turn: &turn::Turn, part: TurnPart) -> usize {
        match part {
            TurnPart::Prompt(index) => index,
            TurnPart::Card(prose) | TurnPart::Prose(prose) => turn.prose[prose].index,
            TurnPart::Gallery {
                prompt: true,
                start,
                ..
            } => turn.prompt[start],
            TurnPart::Gallery { start, .. } => turn.prose[start].index,
            TurnPart::AttachedFiles { start, .. } => turn.prompt[start],
            TurnPart::Steps => turn
                .steps
                .iter()
                .filter(|placed| {
                    self.snapshot.items.get(placed.index).is_some_and(|item| {
                        !turn::is_carded_edit(item) && self.failure_ui.item(&item.id).is_none()
                    })
                })
                .map(|placed| placed.index)
                .min()
                .unwrap_or(usize::MAX),
            TurnPart::Edits => self.turn_edits_first(turn),
            // The line stands for the work beneath it, which follows the prompt.
            TurnPart::Worked => turn
                .steps
                .iter()
                .chain(&turn.prose)
                .map(|placed| placed.index)
                .min()
                .unwrap_or(usize::MAX),
        }
    }

    /// How many rows an exchange draws.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn turn_row_count(&self, turn: &turn::Turn) -> usize {
        let mut rows = 0;
        self.for_each_turn_part(turn, |placement| {
            if matches!(placement, Placement::Row(..)) {
                rows += 1;
            }
        });
        rows
    }

    /// The notices of `turn`, each with the number of its rows drawn before
    /// it: those up to the last, in drawing order, that holds an item at or
    /// before the notice's own. A notice with no item of its own follows
    /// them all, and so does what ended the conversation's last turn.
    pub(in crate::app::chat_ui) fn placed_turn_notices<'s>(
        &'s self,
        turn: &'s turn::Turn,
    ) -> Vec<(usize, &'s failure::Incident)> {
        let mut notices = self.turn_notices(turn).peekable();
        if notices.peek().is_none() {
            return Vec::new();
        }
        let mut firsts = Vec::new();
        self.for_each_turn_part(turn, |placement| {
            if let Placement::Row(part, _) = placement {
                firsts.push(self.turn_part_first(turn, part));
            }
        });
        notices
            .map(|incident| {
                let at = incident.at.filter(|_| !self.ends_with(incident));
                (notice_rows_before(&firsts, at), incident)
            })
            .collect()
    }

    /// Draws `incident`'s notice as a row of the transcript, a line of the
    /// timeline or a card set apart from it.
    pub(super) fn push_notice<'a>(
        &self,
        transcript: &mut VirtualRows<'a>,
        incident: &failure::Incident,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) {
        let anchor = self.find_anchor(&format!("failure:{}", incident.key));
        self.push_notice_row(transcript, incident, reset_controls, anchor);
    }

    /// Draws `incident`'s notice as a row keyed by the incident, reached
    /// through `anchor` whether or not it is drawn.
    pub(super) fn push_notice_row<'a>(
        &self,
        transcript: &mut VirtualRows<'a>,
        incident: &failure::Incident,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
        anchor: iced::advanced::widget::Id,
    ) {
        use std::hash::{Hash, Hasher};
        let (notice, card) = self.failure_notice(incident, reset_controls);
        let open = self.failure_ui.expanded.contains(&incident.key);
        let mut key = crate::fingerprint::hasher();
        ("notice", &incident.key).hash(&mut key);
        let mut revision = crate::fingerprint::hasher();
        (self.failure_ui.revision, open, card).hash(&mut revision);
        let estimate = match (card, open) {
            (true, _) => 120.0,
            (false, true) => 140.0,
            (false, false) => timeline_row(),
        };
        transcript.push_keyed(
            (key.finish(), revision.finish(), estimate),
            vec![anchor.clone()],
            if card { Rhythm::Opening } else { Rhythm::Line },
            widget::container(notice).id(anchor).into(),
        );
    }

    /// Estimated height for a `TurnPart::Steps` row before measurement.
    /// A flat turn draws every visible step/thought and each non-leading
    /// hidden-thinking pause directly; a grouped strip starts at its one-line
    /// header height, and a live one previewing its newest rows adds them,
    /// each with the air above it.
    pub(in crate::app::chat_ui) fn steps_row_estimate(&self, turn: &turn::Turn) -> f32 {
        if !self.flat_steps(turn) {
            let shown = match self.strip_body(turn) {
                step::StripBody::Preview { earlier } => {
                    self.strip_rows(turn).len() - earlier + usize::from(earlier > 0)
                }
                step::StripBody::Closed | step::StripBody::Open => 0,
            };
            return timeline_row() + shown as f32 * (timeline_row() + step::GAP_XS);
        }
        let rows = (self.strip_steps(turn).len() + self.flat_pauses(turn).count()).max(1);
        rows as f32 * timeline_row() + (rows - 1) as f32 * step::GAP_XS
    }

    pub(super) fn push_turn_rows_with<'a>(
        &'a self,
        transcript: &mut VirtualRows<'a>,
        turn: &'a turn::Turn,
        content_width: f32,
        settings: markdown::Settings,
        dark: bool,
        notices: Option<Option<&crate::app::account_ui::resets::Controls>>,
    ) {
        use std::hash::{Hash, Hasher};
        let placed = match notices {
            Some(_) => self.placed_turn_notices(turn),
            None => Vec::new(),
        };
        let reset_controls = notices.flatten();
        let push_notices = |transcript: &mut VirtualRows<'a>, before: usize| {
            for (_, incident) in placed.iter().filter(|(rows, _)| *rows == before) {
                self.push_notice(transcript, incident, reset_controls);
            }
        };
        let items = &self.snapshot.items;
        let mut common = self.turn_common_hasher(turn, dark);
        // The rows keep what they were built with, colours and typography included.
        prose::appearance(&settings).hash(&mut common);
        // Find reaches an exchange through its first row, whether or not
        // that row is mounted, and so does anything drawn before it.
        // Room for the row's own item too, which is usually all it holds.
        let mut leading = Vec::with_capacity(2);
        leading.push(self.find_anchor(&turn.key));
        let mut rows = 0;
        self.for_each_turn_part(turn, |placement| {
            let (part, cached) = match placement {
                // An item that draws nothing of its own, such as one still
                // being prepared, is addressed by the row drawn before it.
                Placement::Unplaced(item) | Placement::Folded(item) => {
                    let id = scroll::item_id(&item.id);
                    match rows {
                        0 => leading.push(id),
                        _ => transcript.alias_last(id),
                    }
                    return;
                }
                Placement::Row(part, cached) => (part, cached),
            };
            let key = self.turn_row_key(turn, part);
            let mut aliases = match rows {
                0 => std::mem::take(&mut leading),
                _ => Vec::with_capacity(1),
            };
            let (item, footer) = match part {
                TurnPart::Steps => {
                    aliases.reserve(turn.steps.len());
                    aliases.extend(
                        turn.steps
                            .iter()
                            .filter_map(|placed| items.get(placed.index))
                            .filter(|item| !turn::is_carded_edit(item))
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
                TurnPart::Edits => {
                    aliases.extend(
                        turn.steps
                            .iter()
                            .filter_map(|placed| items.get(placed.index))
                            .filter(|item| turn::is_carded_edit(item))
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
                TurnPart::Prompt(index) => {
                    let item = &items[index];
                    aliases.push(scroll::item_id(&item.id));
                    let footer = match item.content {
                        ItemContent::Delivery { .. } if !self.delivery_carries_actions(item) => 0.0,
                        _ => MESSAGE_ACTION_FOOTER,
                    };
                    (Some(item), footer)
                }
                TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                    let placed = &turn.prose[prose];
                    let item = &items[placed.index];
                    aliases.push(scroll::item_id(&item.id));
                    let footer = match (part, cached) {
                        (TurnPart::Prose(_), Some(cached)) => {
                            self.prose_action_footer(item, cached, placed.slot)
                        }
                        _ => 0.0,
                    };
                    (Some(item), footer)
                }
                TurnPart::Worked => (None, 0.0),
                TurnPart::Gallery { .. } => {
                    aliases.extend(
                        self.turn_gallery(turn, part)
                            .iter()
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
                TurnPart::AttachedFiles { .. } => {
                    aliases.extend(
                        self.turn_attached_files(turn, part)
                            .iter()
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
            };
            // An exchange the reader or another agent opened is set apart
            // from the one before it. Every other row is spaced by what it
            // and the row above it are, so the timeline reads as one list
            // across the groups it is folded into.
            let rhythm = match part {
                // What another agent or a background task sent is a line
                // of the timeline, like the steps that started it; a compaction
                // divider keeps block breathing room as a structural boundary.
                TurnPart::Prompt(index)
                    if matches!(items[index].content, ItemContent::Delivery { .. }) =>
                {
                    if step::is_compaction_notice(&items[index].content) {
                        Rhythm::Block
                    } else {
                        Rhythm::Line
                    }
                }
                _ if rows == 0 && self.prompt_shown(turn) => Rhythm::Opening,
                // The next of several sent together leaves room for its
                // actions above it.
                TurnPart::Prompt(_) => Rhythm::Opening,
                TurnPart::Steps | TurnPart::Worked | TurnPart::Card(_) => Rhythm::Line,
                // Pictures are read as a whole, as one image is, and the
                // cards of what changed as one block of them.
                TurnPart::Gallery { .. } | TurnPart::AttachedFiles { .. } | TurnPart::Edits => {
                    Rhythm::Block
                }
                TurnPart::Prose(prose) => self.placed_rhythm(&turn.prose[prose]),
            };
            let estimate = match (part, item) {
                // Its tiles' room is known before any picture arrives.
                (TurnPart::Gallery { .. }, _) => self.gallery_estimate(turn, part, content_width),
                (TurnPart::AttachedFiles { .. }, _) => {
                    self.attached_files_estimate(turn, part, content_width)
                }
                (TurnPart::Edits, _) => self.turn_edits_estimate(turn),
                (TurnPart::Worked, _) => timeline_row(),
                (TurnPart::Card(_), Some(_)) => coordination::card_estimate(cached),
                (_, Some(item)) => row_estimate(item, rhythm, footer, content_width),
                // A flat turn draws every visible row directly; a grouped
                // strip starts at its single summary line.
                (_, None) => self.steps_row_estimate(turn),
            };
            if rows == 0 {
                push_notices(transcript, 0);
            }
            rows += 1;
            let fingerprint = self.turn_part_fingerprint(turn, part, key, cached, &common);
            transcript.lazy(
                key,
                fingerprint,
                estimate,
                aliases,
                Some(rhythm),
                footer,
                move || {
                    retained::kept(fingerprint, move || {
                        self.turn_part_view(turn, part, settings)
                    })
                },
            );
            push_notices(transcript, rows);
        });
        if rows == 0 {
            // An exchange that draws nothing yet is still reached through a
            // row of its own, which takes no room: the rows around it are
            // spaced as if it were not there.
            let mut key = crate::fingerprint::hasher();
            (0u8, &turn.key).hash(&mut key);
            transcript.lazy(
                key.finish(),
                common.finish(),
                0.0,
                leading,
                None,
                0.0,
                || widget::Space::new().into(),
            );
            push_notices(transcript, 0);
        }
    }

    /// The newest exchanges, read-only, for a glance from outside the pane:
    /// the same rows as the transcript, bottom-aligned in whatever height the
    /// caller gives them, with what the agent is doing now beneath. It holds
    /// nothing while the chat's transcript is not loaded.
    pub(in crate::app) fn transcript_preview(&self) -> Option<Element<'_, Message>> {
        if self.turns.is_empty() {
            return None;
        }
        let dark = cosmic::theme::is_dark();
        let active_theme = cosmic::theme::active();
        let markdown_settings = design::markdown_settings(&active_theme, design::text_transcript());
        let mut transcript = VirtualRows::new();
        // The preview shows the end of the conversation, which the last few
        // exchanges fill however long it has run.
        let tail = self.turns.len().saturating_sub(PREVIEW_TURNS);
        for turn in &self.turns[tail..] {
            self.push_turn_rows(
                &mut transcript,
                turn,
                super::super::layout::READING_COLUMN,
                markdown_settings,
                dark,
            );
        }
        // The preview is a picture of the chat, so it carries no failure
        // control to press.
        if let Some((glyph, label)) = self.timeline_activity(false, None)
            && let Some(row) = self.closing_row(glyph, label, None, None)
        {
            transcript.push_line(row);
        }
        Some(self.observe_page_cards(transcript.children, Default::default()))
    }

    /// One exchange alone, every row of it mounted, as the transcript draws
    /// it.
    #[cfg(test)]
    pub(super) fn turn_view<'a>(
        &'a self,
        turn: &'a turn::Turn,
        settings: markdown::Settings,
        dark: bool,
    ) -> Element<'a, Message> {
        self.turn_view_in(
            turn,
            settings,
            dark,
            virtualized::Viewport {
                top: 0.0,
                height: 1.0e9,
                bottom: false,
            },
        )
    }

    /// One exchange alone, with the rows within `viewport` mounted.
    #[cfg(test)]
    pub(super) fn turn_view_in<'a>(
        &'a self,
        turn: &'a turn::Turn,
        settings: markdown::Settings,
        dark: bool,
        viewport: virtualized::Viewport,
    ) -> Element<'a, Message> {
        let mut rows = VirtualRows::new();
        self.push_turn_rows(
            &mut rows,
            turn,
            super::super::layout::READING_COLUMN,
            settings,
            dark,
        );
        let window = std::rc::Rc::new(std::cell::Cell::new(Some(viewport)));
        virtualized::column(rows.children, window)
    }

    #[cfg(test)]
    pub(in crate::app::chat_ui) fn find_turn_view_for_test(&self) -> Element<'_, Message> {
        let settings =
            design::markdown_settings(&cosmic::theme::active(), design::text_transcript());
        self.turn_view(&self.turns[0], settings, cosmic::theme::is_dark())
    }

    pub(in crate::app::chat_ui) fn find_turn_matches(&self, key: &str) -> bool {
        self.find_matches.contains(key)
    }

    /// Everything an exchange draws, as one value: it changes when any of
    /// the exchange's rows would be drawn again.
    #[cfg(test)]
    pub(super) fn turn_fingerprint(&self, turn: &turn::Turn, dark: bool) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = self.turn_common_hasher(turn, dark);
        self.turn_row_fingerprints(turn, dark).hash(&mut hasher);
        hasher.finish()
    }

    /// Each row an exchange draws, with the value that decides whether it
    /// is drawn again.
    #[cfg(test)]
    pub(super) fn turn_row_fingerprints(
        &self,
        turn: &turn::Turn,
        dark: bool,
    ) -> Vec<(TurnPart, u64)> {
        let common = self.turn_common_hasher(turn, dark);
        let mut rows = Vec::new();
        self.for_each_turn_part(turn, |placement| {
            if let Placement::Row(part, cached) = placement {
                let key = self.turn_row_key(turn, part);
                rows.push((
                    part,
                    self.turn_part_fingerprint(turn, part, key, cached, &common),
                ));
            }
        });
        rows
    }

    /// Visits, in order, where each item of an exchange is drawn: the rows
    /// it draws, with the prepared body each draws from, and the items that
    /// draw none of their own.
    pub(super) fn for_each_turn_part<'a>(
        &'a self,
        turn: &turn::Turn,
        mut visit: impl FnMut(Placement<'a>),
    ) {
        let items = &self.snapshot.items;
        let gallery = |indices: &mut dyn Iterator<Item = usize>| {
            images::tiles::run_length(
                indices.map(|index| items.get(index).is_some_and(|item| self.tiled(item))),
            )
        };
        let closed = self.closed_fold(turn);
        // What another agent sent within a closed fold folds with its work.
        let mut position = match closed {
            Some(fold) if !fold.asked => {
                turn.prompt
                    .iter()
                    .filter_map(|&index| items.get(index))
                    .for_each(|item| visit(Placement::Folded(item)));
                turn.prompt.len()
            }
            _ => 0,
        };
        while let Some(&index) = turn.prompt.get(position) {
            let len = gallery(&mut turn.prompt[position..].iter().copied());
            if len > 1 {
                visit(Placement::Row(
                    TurnPart::Gallery {
                        prompt: true,
                        start: position,
                        len,
                    },
                    None,
                ));
                position += len;
                continue;
            }
            let files = turn.prompt[position..]
                .iter()
                .take_while(|&&index| {
                    items
                        .get(index)
                        .is_some_and(|item| item.content.attached_file().is_some())
                })
                .count();
            if files > 1 {
                visit(Placement::Row(
                    TurnPart::AttachedFiles {
                        start: position,
                        len: files,
                    },
                    None,
                ));
                position += files;
                continue;
            }
            position += 1;
            let Some(item) = items.get(index) else {
                continue;
            };
            let cached = self.cache.get(row_cache_key(&self.parent_cache_keys, item));
            // A delivery is drawn once its body is parsed, as an answer is.
            if matches!(item.content, ItemContent::Delivery { .. }) && cached.is_none() {
                visit(Placement::Unplaced(item));
            } else {
                visit(Placement::Row(TurnPart::Prompt(index), cached));
            }
        }
        if turn.fold.as_ref().is_some_and(|fold| fold.line.is_some()) {
            visit(Placement::Row(TurnPart::Worked, None));
        }
        // A closed fold draws the exchange's answer alone, and its line
        // stands for the rest, which is reached through it.
        let answer = match closed {
            Some(fold) => {
                let answer = fold.answer.unwrap_or(turn.prose.len());
                turn.steps
                    .iter()
                    .chain(&turn.prose[..answer])
                    .filter_map(|placed| items.get(placed.index))
                    .for_each(|item| visit(Placement::Folded(item)));
                answer
            }
            None => {
                self.visit_turn_work(turn, &mut visit);
                0
            }
        };
        let mut position = answer;
        while let Some(placed) = turn.prose.get(position) {
            let len = gallery(&mut turn.prose[position..].iter().map(|placed| placed.index));
            if len > 1 {
                visit(Placement::Row(
                    TurnPart::Gallery {
                        prompt: false,
                        start: position,
                        len,
                    },
                    None,
                ));
                position += len;
                continue;
            }
            let at = position;
            position += 1;
            let Some(item) = items.get(placed.index) else {
                continue;
            };
            let cached = Some(item)
                .filter(|item| self.failure_ui.item(&item.id).is_none())
                .and_then(|item| self.cache.get(row_cache_key(&self.parent_cache_keys, item)));
            visit(match cached {
                Some(prepared)
                    if placed.slot == turn::Slot::Card && prepared.coordination.is_some() =>
                {
                    Placement::Row(TurnPart::Card(at), cached)
                }
                Some(_) => Placement::Row(TurnPart::Prose(at), cached),
                None => Placement::Unplaced(item),
            });
        }
    }

    /// Visits the rows of `turn`'s work: its strip of steps and the cards of
    /// the files they edited.
    fn visit_turn_work<'a>(&'a self, turn: &turn::Turn, visit: &mut impl FnMut(Placement<'a>)) {
        let items = &self.snapshot.items;
        let steps = || {
            turn.steps
                .iter()
                .filter_map(|placed| items.get(placed.index))
        };
        // A step shown as a failure is drawn as one rather than in
        // `TurnPart::Steps`, and succeeded file edits are always drawn once via
        // `TurnPart::Edits` directly beneath it (never duplicated). Emit
        // `TurnPart::Steps` whenever at least one non-omitted step or thought
        // remains.
        let has_visible_steps = steps()
            .any(|item| !turn::is_carded_edit(item) && self.failure_ui.item(&item.id).is_none());
        if has_visible_steps {
            visit(Placement::Row(TurnPart::Steps, None));
        } else {
            steps()
                .filter(|item| !turn::is_carded_edit(item))
                .for_each(|item| visit(Placement::Unplaced(item)));
        }
        if self.turn_has_edits(turn) {
            visit(Placement::Row(TurnPart::Edits, None));
        }
    }

    /// What names a row of an exchange from one frame to the next: the item
    /// it draws, or the exchange whose steps its strip folds.
    pub(super) fn turn_row_key(&self, turn: &turn::Turn, part: TurnPart) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut key = crate::fingerprint::hasher();
        match part {
            TurnPart::Steps => (1u8, &turn.key).hash(&mut key),
            TurnPart::Worked => (7u8, turn.fold.as_ref().map(|fold| &fold.key)).hash(&mut key),
            TurnPart::Edits => (5u8, &turn.key).hash(&mut key),
            TurnPart::Prompt(index) | TurnPart::Card(index) | TurnPart::Prose(index) => {
                let (kind, index) = match part {
                    TurnPart::Prompt(_) => (2u8, index),
                    _ => (3u8, turn.prose[index].index),
                };
                let item = &self.snapshot.items[index];
                (kind, &item.id).hash(&mut key);
                if self.colliding_row_ids.contains(&item.id) {
                    index.hash(&mut key);
                }
            }
            TurnPart::Gallery { .. } => (
                4u8,
                self.turn_gallery(turn, part).first().map(|item| &item.id),
            )
                .hash(&mut key),
            TurnPart::AttachedFiles { .. } => (
                5u8,
                self.turn_attached_files(turn, part)
                    .first()
                    .map(|item| &item.id),
            )
                .hash(&mut key),
        }
        key.finish()
    }

    /// What every row of an exchange draws alike, ready for each row to add
    /// its own.
    pub(super) fn turn_common_hasher(
        &self,
        turn: &turn::Turn,
        dark: bool,
    ) -> crate::fingerprint::Hasher {
        use std::hash::Hash;
        let mut hasher = crate::fingerprint::hasher();
        (
            self.target,
            dark,
            self.syntax_theme,
            self.failure_ui.revision,
            self.edits_messages(),
        )
            .hash(&mut hasher);
        for incident in &self.failure_ui.incidents {
            self.failure_ui
                .expanded
                .contains(&incident.key)
                .hash(&mut hasher);
        }
        turn.key.hash(&mut hasher);
        (turn.prompt.first() == Some(&0) && self.starts_with_task()).hash(&mut hasher);
        self.find
            .as_ref()
            .filter(|_| self.find_turn_matches(&turn.key))
            .map(|_| {
                (
                    self.find_navigation.search_epoch(),
                    find_navigation::render_revision(self.target),
                )
            })
            .hash(&mut hasher);
        hasher
    }

    /// Everything one row of an exchange draws, folded into the value that
    /// decides whether it is drawn again.
    ///
    /// It reads the items' change tokens rather than their bodies, so it
    /// costs the same for a one-line answer as for a long one.
    pub(super) fn turn_part_fingerprint(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        key: u64,
        cached: Option<&CachedItem>,
        common: &crate::fingerprint::Hasher,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let items = &self.snapshot.items;
        let mut hasher = common.clone();
        // The key names the row's own item, or its exchange's strip.
        key.hash(&mut hasher);
        let coordinating = match part {
            TurnPart::Prompt(index) => {
                0u8.hash(&mut hasher);
                (self.edits_messages() && self.opens_turn(index)).hash(&mut hasher);
                self.hash_turn_item(index, cached, None, &mut hasher)
            }
            TurnPart::Steps => {
                1u8.hash(&mut hasher);
                (&turn.summary, self.strip_status(turn)).hash(&mut hasher);
                self.opened.get(&turn.key).hash(&mut hasher);
                self.tool_groups_expanded.hash(&mut hasher);
                // The live group previews its newest rows, and a preview the
                // reader read in stays once the work ends.
                turn.live.hash(&mut hasher);
                self.kept_previews.get(&turn.key).hash(&mut hasher);
                (self.flat_steps(turn), turn.thinking, &turn.pauses).hash(&mut hasher);
                // A running group's live timer reads the shared clock on redraw
                // without rebuilding the row; a finished one hashes its settled
                // duration.
                if turn.running {
                    (true, turn.started_at()).hash(&mut hasher);
                } else {
                    (false, turn.working_for(0)).hash(&mut hasher);
                }
                let mut coordinating = false;
                for placed in &turn.steps {
                    let Some(item) = items.get(placed.index) else {
                        continue;
                    };
                    item.id.hash(&mut hasher);
                    coordinating |= self.hash_turn_item(
                        placed.index,
                        self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                        Some(placed.slot),
                        &mut hasher,
                    );
                }
                coordinating
            }
            TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                2u8.hash(&mut hasher);
                let placed = &turn.prose[prose];
                self.prose_continues(placed.index, placed.slot)
                    .hash(&mut hasher);
                Self::stops_at(
                    &self.snapshot.items,
                    placed.index,
                    placed.slot,
                    self.at_work(),
                )
                .hash(&mut hasher);
                self.hash_turn_item(placed.index, cached, Some(placed.slot), &mut hasher)
            }
            TurnPart::Edits => {
                4u8.hash(&mut hasher);
                self.hash_turn_edits(turn, &mut hasher);
                false
            }
            TurnPart::Worked => {
                6u8.hash(&mut hasher);
                turn.fold.hash(&mut hasher);
                turn.fold
                    .as_ref()
                    .map(|fold| self.fold_open(fold))
                    .hash(&mut hasher);
                false
            }
            TurnPart::Gallery { .. } => {
                3u8.hash(&mut hasher);
                for index in Self::turn_gallery_indices(turn, part) {
                    let Some(item) = self.snapshot.items.get(index) else {
                        continue;
                    };
                    item.id.hash(&mut hasher);
                    self.hash_turn_item(
                        index,
                        self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                        None,
                        &mut hasher,
                    );
                }
                false
            }
            TurnPart::AttachedFiles { .. } => {
                5u8.hash(&mut hasher);
                for &index in Self::turn_attached_file_indices(turn, part) {
                    let Some(item) = self.snapshot.items.get(index) else {
                        continue;
                    };
                    item.id.hash(&mut hasher);
                    self.hash_turn_item(
                        index,
                        self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                        None,
                        &mut hasher,
                    );
                }
                false
            }
        };
        if coordinating {
            for agent in &self.snapshot.subagents {
                (&agent.id, &agent.kind, &agent.description, &agent.model).hash(&mut hasher);
                self.hash_agent_state(agent, &mut hasher);
            }
            for child in &self.activity.children {
                (child.agent, &child.name, &child.task).hash(&mut hasher);
            }
            // The client replaces its map whenever it learns an address, and a
            // new handle brings its own.
            std::sync::Arc::as_ptr(&self.agent_addresses).hash(&mut hasher);
            self.model_catalogs.borrow().version().hash(&mut hasher);
        }
        hasher.finish()
    }

    /// What a row saying how `agent` stands draws from it.
    pub(super) fn hash_agent_state(
        &self,
        agent: &chat::Subagent,
        hasher: &mut crate::fingerprint::Hasher,
    ) {
        use std::hash::Hash;
        (
            agent.status,
            agent.waiting,
            agent.unloaded(),
            self.agent_work.get(&agent.id),
            // Why it failed.
            (agent.status == chat::ToolStatus::Failed).then_some(&agent.detail),
        )
            .hash(hasher);
        // While live, the row's elapsed widget reads the shared clock directly;
        // once settled, the fixed duration is hashed.
        if agent.is_live() {
            (true, agent_start_ms(agent)).hash(hasher);
        } else {
            (
                false,
                agent_elapsed_ms(agent, None).map(|millis| millis / 1_000),
            )
                .hash(hasher);
        }
    }

    /// What one item of an exchange, drawn from `cached`, contributes to its
    /// row's fingerprint beside the item's identity, which the caller adds,
    /// and whether it coordinates other agents, so that the row also tracks
    /// them.
    pub(super) fn hash_turn_item(
        &self,
        index: usize,
        cached: Option<&CachedItem>,
        slot: Option<turn::Slot>,
        hasher: &mut crate::fingerprint::Hasher,
    ) -> bool {
        use std::hash::Hash;
        let item = &self.snapshot.items[index];
        // The latest observation can change at provider heartbeat speed even
        // when the rendered content is unchanged.
        (
            self.row_owners.identity(item),
            item.started_at.or(item.at),
            slot,
            self.row_expanded(item),
        )
            .hash(hasher);
        if let Some(caption) = self.stopped_turn_caption(item) {
            caption.hash(hasher);
        }
        if item.content.is_step() {
            disclosure::item_duration_fingerprint(item).hash(hasher);
            self.step_wait(item).hash(hasher);
        }
        if slot == Some(turn::Slot::Thinking) {
            // A newer turn starting does not revive old reasoning that
            // already has another item after it.
            let finished = reasoning_finished(
                &self.snapshot.items,
                self.snapshot.busy && !self.snapshot.has_later,
                index,
            );
            (
                finished,
                reasoning_elapsed(
                    &self.snapshot.items,
                    index,
                    finished,
                    self.snapshot
                        .finished_at
                        .filter(|_| !self.snapshot.has_later),
                ),
            )
                .hash(hasher);
        }
        // Only this item's controls change on copy: which of them its last
        // copy answers at, and what it said there. Copying again refreshes
        // how long that shows without changing what is drawn.
        self.row_copy_feedback(item)
            .map(|feedback| (&feedback.key, feedback.refusal.as_deref()))
            .hash(hasher);
        self.open_quote(item).hash(hasher);
        cached
            .map(|cached| {
                (
                    cached.token,
                    cached.revision,
                    // Fixed footer strings change only when the displayed
                    // minute/date changes, not on every provider heartbeat.
                    cached.stamp.as_ref().map(|(_, label, full)| (label, full)),
                    cached.image.as_ref().map(iced::widget::image::Handle::id),
                    cached.image_source.is_some(),
                    self.preview_requested(item),
                    cached.image_wait.is_some(),
                    cached.image_unavailable,
                    (cached.image_unreadable, cached.image_passing),
                )
            })
            .hash(hasher);
        // A running or failed change draws its cards in its step, again as
        // their patches are read and styled in the background.
        if let Some(cached) = cached.filter(|cached| !cached.edits.is_empty()) {
            (self.syntax_theme, cached.edit_previews(self.syntax_theme)).hash(hasher);
        }
        // What a Markdown image draws lives with the conversation, so a
        // preview that finished decoding redraws the row showing it.
        if cached.is_some_and(CachedItem::shows_figures) {
            self.figures.version().hash(hasher);
        }
        // So does a page card, as its preview arrives.
        for page in cached
            .and_then(|cached| cached.coordination.as_ref())
            .into_iter()
            .flat_map(|coordinated| coordinated.shown_pages())
        {
            self.page_previews.revisions(page.id).hash(hasher);
        }
        // An agent's report says how the agent stands now, so it tracks that
        // agent, and which agent its sender names. A heading that names its
        // sender as this conversation lists it changes when the listing does.
        // Nothing else a delivery says depends on either.
        if let ItemContent::Delivery {
            from,
            sender,
            summary,
            ..
        } = &item.content
            && (from.is_empty() || from == sender)
            && !sender.is_empty()
        {
            if delivery_names_agent(from, sender, summary) {
                if let Some(agent) = self.subagent(sender) {
                    self.hash_agent_state(agent, hasher);
                }
                std::sync::Arc::as_ptr(&self.agent_addresses).hash(hasher);
            }
            self.listed_agent_name(sender).hash(hasher);
        }
        // A coordinating step names agents by what this conversation calls
        // them, links their transcripts while it lists them, tells how those
        // it left in the background are doing, and remembers which of its
        // parts the reader unfolded.
        if !cached.is_some_and(|cached| cached.coordination.is_some()) {
            return false;
        }
        let mut unfolded: Vec<&str> = self
            .unfolded
            .iter()
            .filter(|key| {
                key.strip_prefix(row_cache_key(&self.parent_cache_keys, item))
                    .is_some_and(|part| part.starts_with('#'))
            })
            .map(String::as_str)
            .chain(self.row_unfolded_parts(item))
            .collect();
        unfolded.sort_unstable();
        unfolded.hash(hasher);
        // A launch's open detail holds what its agent reported.
        self.folded_report(item)
            .map(|(report, reported)| (&report.id, reported.token, reported.revision))
            .hash(hasher);
        true
    }

    /// Whether the next row continues this message's displayed prose.
    pub(super) fn prose_continues(&self, index: usize, slot: turn::Slot) -> bool {
        self.selected_subagent.is_none()
            && slot != turn::Slot::Thinking
            && self.prose_layout.continuations.contains_key(&(index + 1))
    }

    /// Whether the newest item shown may be one the agent goes on from: its
    /// turn is open, or a subagent of it is still at work. The closing
    /// caption, such as "Finished 5 min ago", waits for the same.
    pub(super) fn at_work(&self) -> bool {
        !self.snapshot.has_later && !self.snapshot.exited && self.snapshot.holds_work()
    }

    /// Whether the agent stopped with the words at `index` of `items`, rather
    /// than going on to work or to say more. While it is `working`, the last
    /// of them don't tell yet: a sentence it writes before a command is drawn
    /// as what it will be, so the command moves nothing.
    pub(super) fn stops_at(
        items: &[Arc<chat::Item>],
        index: usize,
        slot: turn::Slot,
        working: bool,
    ) -> bool {
        slot == turn::Slot::Prose
            && items
                .get(index + 1)
                .map_or(!working, |next| next.role != chat::Role::Assistant)
    }

    /// Whether the agent, `working` or not, stopped with the last words of
    /// `turn`.
    pub(super) fn turn_ends_with_answer(&self, turn: &turn::Turn, working: bool) -> bool {
        turn.prose.last().is_some_and(|last| {
            Self::stops_at(&self.snapshot.items, last.index, last.slot, working)
        })
    }

    /// The rhythm of an exchange's prose, which may go on from the row above.
    pub(super) fn placed_rhythm(&self, placed: &turn::Placed) -> Rhythm {
        let rhythm = Self::prose_rhythm(
            &self.snapshot.items,
            placed.index,
            placed.slot,
            false,
            self.at_work(),
        );
        self.prose_layout
            .continuations
            .get(&placed.index)
            .filter(|_| placed.slot != turn::Slot::Thinking)
            .map_or(rhythm, |&seam| Rhythm::Continuation {
                seam,
                answer: rhythm == Rhythm::Answer,
            })
    }

    /// The rhythm of the item at `index` of `items`, whose agent may still be
    /// `working`.
    pub(super) fn prose_rhythm(
        items: &[Arc<chat::Item>],
        index: usize,
        slot: turn::Slot,
        card: bool,
        working: bool,
    ) -> Rhythm {
        let item = &items[index];
        if !card
            && matches!(item.content, ItemContent::Text { .. })
            && Self::stops_at(items, index, slot, working)
        {
            Rhythm::Answer
        } else {
            Rhythm::of(item, slot, card)
        }
    }

    /// The room a prose row leaves under it for its hover actions. A
    /// coordination row carries its actions in its context menu instead.
    pub(super) fn prose_action_footer(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        slot: turn::Slot,
    ) -> f32 {
        if slot == turn::Slot::Thinking
            && !(self.row_expanded(item)
                && cached
                    .reasoning
                    .as_ref()
                    .is_some_and(|preview| !preview.first.is_empty()))
        {
            return 0.0;
        }
        if matches!(item.content, ItemContent::Text { .. }) {
            MESSAGE_ACTION_FOOTER
        } else {
            0.0
        }
    }

    /// One row of an exchange, drawing `part` of it.
    pub(super) fn turn_part_view(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let _stage = chat_stage::scope(Stage::TurnBuild);
        let items = &self.snapshot.items;
        let placed = |index: usize| {
            let item = items.get(index)?;
            Some((
                item,
                self.cache
                    .get(row_cache_key(&self.parent_cache_keys, item))?,
            ))
        };
        match part {
            TurnPart::Prompt(index) => {
                let Some(item) = items.get(index) else {
                    return widget::Space::new().into();
                };
                let body = match (
                    &item.content,
                    self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                ) {
                    // Never in the user's own bubble.
                    (ItemContent::Delivery { .. }, Some(cached)) => {
                        self.delivery_view(item, cached, settings)
                    }
                    _ => self.prompt_view(item),
                };
                scroll::item(&item.id, body)
            }
            TurnPart::Worked => self.worked_row(turn),
            TurnPart::Steps => {
                // Turns with at most one visible work step (outside message
                // runs and the live hidden-thinking `strip_stands_for_step`
                // placeholder) render their visible thoughts, single work step,
                // and non-leading hidden-thinking pauses flat on the timeline
                // in chronological order — never wrapped in a collapsible group
                // strip that would have an empty title or repeat the lone step.
                if self.flat_steps(turn) {
                    let mut first_id: Option<&str> = None;
                    let mut work_line = None;
                    let mut rows: Vec<Element<'static, Message>> =
                        Vec::with_capacity(turn.steps.len() + turn.pauses.len());
                    let mut pauses = self.flat_pauses(turn).peekable();
                    let mut push_pauses =
                        |rows: &mut Vec<Element<'static, Message>>, before: usize| {
                            while let Some(pause) = pauses.next_if(|pause| pause.after <= before) {
                                rows.push(pause_text_line(pause.millis));
                            }
                        };
                    for (at, placed_step) in turn.steps.iter().enumerate() {
                        push_pauses(&mut rows, at);
                        let Some((item, cached)) = placed(placed_step.index) else {
                            continue;
                        };
                        if self.omitted_from_strip(item) {
                            continue;
                        }
                        if first_id.is_none() {
                            first_id = Some(item.id.as_str());
                        }
                        let row = if placed_step.slot == turn::Slot::Thinking {
                            self.text_view(
                                placed_step.index,
                                item,
                                cached,
                                turn::Slot::Thinking,
                                settings,
                            )
                        } else {
                            work_line = step::row_line_id(self.target, &self.row_target(item));
                            self.lone_step_view(turn, item, cached, settings)
                        };
                        rows.push(scroll::item(&item.id, row));
                    }
                    push_pauses(&mut rows, turn.steps.len());
                    if rows.is_empty() {
                        return widget::Space::new().into();
                    }
                    let body = self.flat_view(turn, rows, work_line);
                    return match first_id {
                        Some(id) => widget::container(body).id(scroll::steps_id(id)).into(),
                        None => body,
                    };
                }
                let strip = self.step_strip(turn, |shown| {
                    let mut rows = Vec::with_capacity(shown.len());
                    for &row in shown {
                        let at = match row {
                            // Thinking with nothing to read is listed where
                            // it fell among the steps, as a line of its own.
                            step::StripRow::Pause(pause) => {
                                let pause = &turn.pauses[pause];
                                if let Some(item) = items.get(pause.index) {
                                    rows.push(pause_row(&item.id, pause.millis));
                                }
                                continue;
                            }
                            step::StripRow::Step(at) => at,
                        };
                        let placed_step = &turn.steps[at];
                        let Some((item, cached)) = placed(placed_step.index) else {
                            continue;
                        };
                        let key = if self.colliding_row_ids.contains(&item.id) {
                            selection::logical_identity(&item.id, &[9, placed_step.index as u32])
                        } else {
                            selection::logical_identity(&item.id, &[9])
                        };
                        let revision = {
                            use std::hash::{Hash, Hasher};
                            let mut revision = crate::fingerprint::hasher();
                            (
                                cached.revision,
                                self.row_owners.identity(item),
                                self.row_expanded(item),
                                self.stopped_turn_caption(item),
                                cached
                                    .coordination
                                    .as_deref()
                                    .filter(|coordinated| coordinated.is_card())
                                    .map(|coordinated| self.card_disclosure(item, coordinated)),
                            )
                                .hash(&mut revision);
                            revision.finish()
                        };
                        // Header elements are cheap owned metadata; only a
                        // mounted row creates their widget tree and geometry.
                        // A message keeps the row it has alone, its
                        // recipient and how it stands.
                        let row = match cached.coordination.as_deref() {
                            // A thought among the steps is drawn as one
                            // among prose is, folded to its first line.
                            _ if placed_step.slot == turn::Slot::Thinking => self.text_view(
                                placed_step.index,
                                item,
                                cached,
                                turn::Slot::Thinking,
                                settings,
                            ),
                            Some(coordinated) if turn.messages => {
                                self.coordination_card(item, cached, coordinated, settings)
                            }
                            _ => self.step_view(item, cached, settings),
                        };
                        let id = item.id.clone();
                        // A card draws a row for each step its command
                        // took, whether a message run or a mixed card.
                        let lines = cached
                            .coordination
                            .as_deref()
                            .filter(|coordinated| turn.messages || coordinated.is_card())
                            .map_or(1, Coordinated::rows);
                        let mut row = virtualized::Row::once(
                            key,
                            revision,
                            lines as f32 * (timeline_row() + step::GAP_XS),
                            Some(scroll::item_id(&id)),
                            // The air above each row, so the strip's
                            // rows keep the pitch of the rows around
                            // it at both of its ends.
                            move || {
                                widget::container(scroll::item(&id, row))
                                    .padding(iced::Padding::ZERO.top(step::GAP_XS))
                                    .into()
                            },
                        );
                        row.anchor = true;
                        rows.push(row);
                    }
                    rows
                });
                // One measured strip supplies aliases for folded steps;
                // expanded rows below it supply their own, more precise item
                // bounds.
                match self
                    .strip_steps(turn)
                    .first()
                    .and_then(|step| items.get(step.index))
                {
                    Some(item) => widget::container(strip)
                        .id(scroll::steps_id(&item.id))
                        .into(),
                    None => strip,
                }
            }
            TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                let slot = turn.prose[prose].slot;
                let Some((item, cached)) = placed(turn.prose[prose].index) else {
                    return widget::Space::new().into();
                };
                let body = match (&cached.coordination, &item.content) {
                    (Some(coordinated), _) if part == TurnPart::Card(prose) => {
                        self.coordination_card(item, cached, coordinated, settings)
                    }
                    // A thought is a row of the timeline, whose glyph sits
                    // where the words around it start.
                    (_, ItemContent::Text { .. }) if slot == turn::Slot::Thinking => {
                        self.text_view(turn.prose[prose].index, item, cached, slot, settings)
                    }
                    (_, ItemContent::Text { .. }) => step::on_timeline_edge(self.text_view(
                        turn.prose[prose].index,
                        item,
                        cached,
                        slot,
                        settings,
                    )),
                    (_, ItemContent::Image { .. }) => {
                        step::on_timeline_edge(self.image_preview(item, cached))
                    }
                    // Anything else in the answer slot is a step the grouping
                    // did not recognize, drawn the way a step is.
                    _ => self.step_view(item, cached, settings),
                };
                scroll::item(&item.id, body)
            }
            TurnPart::Edits => self.turn_edits_view(turn),
            TurnPart::Gallery { prompt, .. } => {
                let pictures = self.turn_gallery(turn, part);
                let gallery = self.gallery_view(&pictures, prompt);
                // The reader's own pictures are on their side, as their words
                // are; the agent's start where its words do.
                let gallery = if prompt {
                    gallery
                } else {
                    step::on_timeline_edge(gallery)
                };
                scroll::item(&pictures[0].id, gallery)
            }
            TurnPart::AttachedFiles { .. } => {
                let files = self.turn_attached_files(turn, part);
                scroll::item(&files[0].id, self.attached_files_group(&files))
            }
        }
    }

    /// About how tall a wrapped group of attached file chips is in a column
    /// `content_width` wide, before it is drawn.
    pub(super) fn attached_files_estimate(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        content_width: f32,
    ) -> f32 {
        let count = Self::turn_attached_file_indices(turn, part).len();
        let available = content_width.clamp(160.0, PROMPT_MEASURE);
        let per_row = ((available + step::GAP_S) / (160.0 + step::GAP_S))
            .floor()
            .max(1.0) as usize;
        let rows = count.div_ceil(per_row).max(1);
        rows as f32 * ATTACHMENT_CHIP + rows.saturating_sub(1) as f32 * step::GAP_S
    }

    /// The snapshot indices of consecutive attached files in a prompt group.
    pub(super) fn turn_attached_file_indices(turn: &turn::Turn, part: TurnPart) -> &[usize] {
        let TurnPart::AttachedFiles { start, len } = part else {
            return &[];
        };
        &turn.prompt[start..start + len]
    }

    /// The attached file items a prompt chip group draws, in order.
    pub(super) fn turn_attached_files<'a>(
        &'a self,
        turn: &turn::Turn,
        part: TurnPart,
    ) -> Vec<&'a chat::Item> {
        let items = &self.snapshot.items;
        Self::turn_attached_file_indices(turn, part)
            .iter()
            .filter_map(|&index| items.get(index).map(|item| &**item))
            .collect()
    }

    /// About how tall a gallery row of `turn` is in a column `content_width`
    /// wide, before it is drawn.
    pub(super) fn gallery_estimate(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        content_width: f32,
    ) -> f32 {
        let from_reader = matches!(part, TurnPart::Gallery { prompt: true, .. });
        gallery_height(&self.turn_gallery(turn, part), content_width, from_reader)
    }

    /// `pictures`, one after another from one sender, as one gallery. The
    /// reader's own are in the bubble one alone would have, on their side.
    pub(super) fn gallery_view(
        &self,
        pictures: &[&chat::Item],
        from_reader: bool,
    ) -> Element<'static, Message> {
        let gallery = self.image_tiles(pictures);
        if from_reader {
            widget::container(user_bubble(gallery, true, false))
                .align_x(Alignment::End)
                .width(Length::Fill)
                .into()
        } else {
            gallery
        }
    }

    /// The snapshot indices of the pictures a gallery row of `turn` draws, in
    /// order.
    pub(super) fn turn_gallery_indices(turn: &turn::Turn, part: TurnPart) -> Vec<usize> {
        let TurnPart::Gallery { prompt, start, len } = part else {
            return Vec::new();
        };
        if prompt {
            turn.prompt[start..start + len].to_vec()
        } else {
            turn.prose[start..start + len]
                .iter()
                .map(|placed| placed.index)
                .collect()
        }
    }

    /// The pictures a gallery row of `turn` draws, in order.
    pub(super) fn turn_gallery<'a>(
        &'a self,
        turn: &turn::Turn,
        part: TurnPart,
    ) -> Vec<&'a chat::Item> {
        let items = &self.snapshot.items;
        Self::turn_gallery_indices(turn, part)
            .into_iter()
            .filter_map(|index| items.get(index).map(|item| &**item))
            .collect()
    }

    /// What to call an attachment the reader just sent.
    ///
    /// A file has a name, and the name is all the reader needs: the directories
    /// above it are the ones they were just browsing. An inline attachment has
    /// no name at all, because its "path" is the payload itself, so the tail of
    /// it is base64 and the provider's description is the only thing that reads
    /// as a label.
    pub(super) fn attachment_label<'a>(path: &'a str, description: &'a str) -> &'a str {
        if !path.starts_with("data:")
            && let Some(name) = path.rsplit('/').next().filter(|name| !name.is_empty())
        {
            return name;
        }
        if description.is_empty() {
            "Attachment"
        } else {
            description
        }
    }

    /// Why something tried in this pane didn't happen, at the composer
    /// where it was tried. It is a note about that try rather than about the
    /// conversation, so it leaves the turn's outcome and the timeline alone.
    ///
    /// Without one, a draft whose provider isn't installed says so, before
    /// it is tried. That follows Accounts, so it has nothing to dismiss.
    pub(in crate::app::chat_ui) fn composer_note_view(
        &self,
        provider_note: Option<ProviderNote>,
        can_copy_draft: bool,
    ) -> Option<Element<'_, Message>> {
        let mut lines = self.composer_note_lines();
        let (mut note, dismiss, provider_action, tone): (
            Cow<'_, str>,
            bool,
            Option<MissingCliAction>,
            composer_note::NoteTone,
        ) = match lines.next() {
            Some(note) => (note.into(), true, None, self.composer_note_tone()),
            None => {
                let provider_note = provider_note?;
                (
                    provider_note.text.into(),
                    false,
                    Some(provider_note.action),
                    composer_note::NoteTone::Warning,
                )
            }
        };
        let copy_draft = if note != ANTIGRAVITY_NEW_CHAT_NOTE {
            None
        } else if can_copy_draft {
            Some(
                crate::ui_controls::button::secondary("Copy draft to new chat")
                    .on_press(action(Action::NewChatOnAvailableAccount(self.target)))
                    .into(),
            )
        } else {
            note = ANTIGRAVITY_ORIGINAL_HOME_NOTE.into();
            None
        };
        // Nothing can be done about it, and nothing waits for the person.
        let tone = if note == chat::failure::HISTORY_NOT_SAVED {
            composer_note::NoteTone::Info
        } else {
            tone
        };
        let text_color: fn(&cosmic::Theme) -> iced::widget::text::Style = match tone {
            composer_note::NoteTone::Progress | composer_note::NoteTone::Info => design::muted_text,
            composer_note::NoteTone::Warning => design::warning_text,
        };
        let leading: Element<'_, Message> = match tone {
            composer_note::NoteTone::Progress => crate::ui_controls::activity_spinner(
                f32::from(design::COMPACT_ICON_SIZE),
                design::muted_icon_color,
            ),
            composer_note::NoteTone::Info => {
                crate::ui_controls::passive_icon(Icon::Info, design::COMPACT_ICON_SIZE)
            }
            composer_note::NoteTone::Warning => {
                crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE)
            }
        };
        let said = move |line: Cow<'_, str>| {
            design::caption(line.into_owned())
                .live(if dismiss { Live::Polite } else { Live::Off })
                .class(cosmic::theme::Text::Custom(text_color))
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into()
        };
        let mut said_lines: Vec<Element<'_, Message>> = vec![said(note)];
        said_lines.extend(lines.map(|line| said(line.into())));
        let notice = widget::row::with_children(
            [
                leading,
                widget::column::with_children(said_lines)
                    .spacing(step::GAP_XS)
                    .width(Length::Fill)
                    .into(),
            ]
            .into_iter()
            .chain(self.replacement_control())
            .chain(provider_action.and_then(|kind| self.missing_provider_note_control(kind)))
            .chain(dismiss.then(|| {
                small_icon(
                    Icon::Close,
                    "Dismiss",
                    Action::DismissComposerNote(self.target),
                )
            })),
        )
        .spacing(step::GAP_S)
        .align_y(Alignment::Center);
        let content: Element<'_, Message> = match copy_draft {
            Some(copy_draft) => widget::column::with_children([notice.into(), copy_draft])
                .spacing(step::GAP_XS)
                .into(),
            None => notice.into(),
        };
        Some(
            widget::container(content)
                .width(Length::Fill)
                .padding(step::GAP_S)
                .class(design::surface(
                    Some(design::sunken),
                    [design::RADIUS_M, design::RADIUS_M, 0.0, 0.0],
                    false,
                ))
                .into(),
        )
    }

    /// Action shown on a draft's missing-CLI composer note so the reader can
    /// install the selected agent or open Accounts directly from the note.
    fn missing_provider_note_control(
        &self,
        kind: MissingCliAction,
    ) -> Option<Element<'_, Message>> {
        let provider = self.session.launch.provider;
        let id = card_control_id(self.target.card, "chat-missing-cli-action");
        match kind {
            MissingCliAction::Install { installing } => {
                let button =
                    crate::ui_controls::button::secondary(install_provider_label(provider))
                        .compact()
                        .instead("Installing…", installing)
                        .id(id)
                        .on_press(Message::AccountUi(crate::app::account_ui::Action::Install(
                            provider,
                        )));
                Some(if installing {
                    crate::interaction::tooltip(button, "Show its tab")
                } else {
                    crate::interaction::tooltip(
                        button,
                        format!("Runs {}", crate::account::install::command(provider)),
                    )
                })
            }
            MissingCliAction::OpenAccounts => Some(
                crate::ui_controls::button::secondary("Open Accounts")
                    .compact()
                    .id(id)
                    .on_press(Message::AccountUi(crate::app::account_ui::Action::OpenPane))
                    .into(),
            ),
            MissingCliAction::Installed => None,
        }
    }

    /// What lets the person settle what the note shown says stands in for
    /// their choices for new chats.
    fn replacement_control(&self) -> Option<Element<'_, Message>> {
        use crate::new_agents::{Replaced, Unavailable};
        let target = self.target;
        let (label, message) = match self.noted_replacement()? {
            Replaced::Harness {
                why: Unavailable::TurnedOff,
                ..
            } => ("Open Settings", action(Action::OpenAgentSettings)),
            Replaced::Harness { .. } => (
                "Open Accounts",
                Message::AccountUi(crate::app::account_ui::Action::OpenPane),
            ),
            Replaced::Model { .. } | Replaced::Effort { .. } => {
                ("Change", action(Action::ModelPicker(target, true)))
            }
            Replaced::Permission { used, .. } => (
                if used.is_some() { "Change" } else { "Choose" },
                action(Action::PermissionPicker(target, true)),
            ),
        };
        Some(
            crate::ui_controls::button::quiet(label)
                .compact()
                .id(card_control_id(target.card, "chat-replacement"))
                .on_press(message)
                .into(),
        )
    }

    /// Says, where the queue was, that what a provider which did not come
    /// back was holding is now the reader's draft, and was not sent again.
    pub(super) fn restored_waiting_notice(&self) -> Option<Element<'_, Message>> {
        let restored = self.restored_waiting.as_ref()?;
        let text = restored.caption();
        let mut parts = vec![
            crate::ui_controls::passive_icon(Icon::History, design::COMPACT_ICON_SIZE),
            design::caption(text).width(Length::Fill).into(),
        ];
        // Whoever pasted one has it nowhere else.
        if !restored.others.is_empty() {
            parts.push(small_icon(
                Icon::Copy,
                if restored.others.len() == 1 {
                    "Copy the message that isn’t in your draft"
                } else {
                    "Copy the messages that aren’t in your draft"
                },
                Action::CopyLeftOutMessages(self.target),
            ));
        }
        parts.push(small_icon(
            Icon::Close,
            "Dismiss",
            Action::DismissRestoredWaiting(self.target),
        ));
        Some(
            widget::container(
                widget::row::with_children(parts)
                    .spacing(step::GAP_S)
                    .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding(step::GAP_S)
            .class(design::surface(
                Some(design::sunken),
                [design::RADIUS_M, design::RADIUS_M, 0.0, 0.0],
                false,
            ))
            .into(),
        )
    }

    /// The messages waiting to be sent, docked on the composer.
    ///
    /// One list whoever holds a message - the provider's own queue or this
    /// chat, for a provider without one - because a reader asks the same of
    /// each: what is waiting, when it goes, and how to change their mind. A
    /// row is a glance rather than the message, so the list stays a list at
    /// a hundred entries; revising one takes it back into the composer, the
    /// one place that edits text and files.
    ///
    /// While the pane is `transitioning` its entries stay listed, but nothing
    /// in them can be pressed, as for the composer's other controls: the
    /// conversation takes no change then.
    ///
    /// `enter_sends` says which key sends, for Send now to name it. `width` is
    /// the composer's, which decides what a row has room to say.
    pub(super) fn queue_view<'a>(
        &'a self,
        transitioning: bool,
        enter_sends: bool,
        width: f32,
    ) -> Option<Element<'a, Message>> {
        let target = self.target;
        let caps = &self.snapshot.capabilities;
        let available = !transitioning && !self.disconnected && !self.provider_stopped();
        let control = |icon, label, entry, action, enabled| QueueControl {
            icon,
            label,
            entry,
            words: None,
            action,
            enabled,
            disabled_reason: None,
        };
        let copy = |text: &str, source: QueueCopy| {
            (!text.is_empty()).then(|| Action::CopyQueued(target, source))
        };
        let mut rows = Vec::new();
        let held = self.queue_held();
        let send_now = self.send_now_standing();
        let overdue = self.send_now_overdue();
        let compacting = self.waiting_for_compaction();
        let after_stop = self.queue_after_stop();
        let waits_for_answer = self.waits_for_answer_above();
        for queued in &self.snapshot.queued_messages {
            if self.queue_taken_back(&queued.id) {
                continue;
            }
            let entry = QueueEntry::Provider(queued.id.clone());
            let recalling = self.is_recalling(&queued.id);
            let available = available && !recalling;
            let preview = self
                .provider_queue
                .borrow_mut()
                .get(&self.snapshot, &queued.id);
            let copy = preview.as_ref().and_then(|preview| {
                copy(
                    &queued.text,
                    QueueCopy::Provider(Arc::downgrade(preview), queued.id.clone()),
                )
            });
            let mut controls = Vec::new();
            // Already with the agent, it can only be copied.
            let with_agent = queued.delivery == chat::QueueDelivery::WithAgent;
            if caps.queue_start && !with_agent {
                controls.push(QueueControl {
                    icon: Icon::ChevronUp,
                    label: if held {
                        "Send this now"
                    } else {
                        "Send next, ahead of the rest"
                    },
                    entry: if held { "Send this now" } else { "Send next" },
                    words: Some(if held { "Send this now" } else { "Send next" }),
                    action: Action::Command(
                        target,
                        Command::StartQueued {
                            id: queued.id.clone(),
                        },
                    ),
                    enabled: available,
                    disabled_reason: None,
                });
            }
            if caps.queue_remove && !with_agent {
                // An entry the composer cannot hold whole keeps the control,
                // so its absence is not left to be wondered at.
                let from_others = queued.sent_by_others();
                controls.push(QueueControl {
                    disabled_reason: if from_others {
                        Some("Marked as sent by another agent or cagents, so you can't edit it; you can still remove it")
                    } else {
                        (!queued.editable).then_some(
                            "Too large or too rich to edit here; it can still be removed",
                        )
                    },
                    ..control(
                        Icon::Edit,
                        "Take back to edit",
                        "Take back to edit",
                        Action::TakeBackQueued(target, Some(entry.clone())),
                        available && queued.editable && !from_others,
                    )
                });
                controls.push(control(
                    Icon::Close,
                    "Remove from the queue",
                    "Remove from the queue",
                    Action::RemoveQueued(target, entry),
                    available,
                ));
            }
            rows.push(QueueRow {
                key: queue_row_key("provider", queued.id.as_bytes()),
                timing: match QueueTiming::of_provider_message(
                    queued.delivery,
                    recalling,
                    held,
                    send_now,
                    compacting,
                    after_stop,
                ) {
                    QueueTiming::Leaving if overdue => QueueTiming::Overdue,
                    QueueTiming::NextTurn if waits_for_answer => QueueTiming::WaitingForAnswer,
                    timing => timing,
                },
                text: preview.as_ref().map_or_else(
                    || Cow::Borrowed("Message"),
                    |preview| Cow::Owned(preview.preview.to_string()),
                ),
                full: if preview.is_some() { &queued.text } else { "" },
                attachments: &queued.attachments,
                copy,
                controls,
            });
        }
        // A message on its way to the provider's queue, or to steer the
        // turn, joins the list at once; the provider's own listing replaces
        // it once it has the message.
        for unconfirmed in self
            .commands
            .unconfirmed()
            .iter()
            .filter(|unconfirmed| !unconfirmed.outgoing.in_transcript())
        {
            let outgoing = &unconfirmed.outgoing;
            let standing = self.standing(unconfirmed);
            rows.push(QueueRow {
                key: queue_row_key("outgoing", outgoing.delivery.as_bytes()),
                timing: QueueTiming::Unconfirmed(standing),
                text: outgoing.preview.as_str().into(),
                full: outgoing.prompt.text(),
                attachments: &outgoing.prompt.attachments,
                copy: copy(
                    outgoing.prompt.text(),
                    QueueCopy::Initial(Arc::downgrade(&outgoing.prompt.source)),
                ),
                controls: self.unconfirmed_queue_controls(
                    outgoing.delivery,
                    standing == commands::Standing::Unknown(true),
                ),
            });
        }
        // One the provider took goes when its own listing says; until that
        // listing has it, when it was asked to.
        let leaving = self
            .commands
            .accepted()
            .map(|outgoing| (outgoing, true))
            .chain(self.commands.unsent().map(|outgoing| (outgoing, false)));
        for (outgoing, taken) in leaving.filter(|(outgoing, _)| !outgoing.in_transcript()) {
            rows.push(QueueRow {
                key: queue_row_key("outgoing", outgoing.delivery.as_bytes()),
                timing: match outgoing.mode {
                    _ if !taken => QueueTiming::Leaving,
                    // Written since the stop, it goes after it.
                    PromptMode::Queue if after_stop.is_some() => QueueTiming::AfterStop,
                    PromptMode::Steer if compacting => QueueTiming::AfterCompaction,
                    PromptMode::Steer => QueueTiming::NextStep,
                    _ => QueueTiming::NextTurn,
                },
                text: outgoing.preview.as_str().into(),
                full: outgoing.prompt.text(),
                attachments: &outgoing.prompt.attachments,
                copy: copy(
                    outgoing.prompt.text(),
                    QueueCopy::Initial(Arc::downgrade(&outgoing.prompt.source)),
                ),
                controls: Vec::new(),
            });
        }
        for followup in &self.followups {
            if self.shown_as_sent(followup) {
                continue;
            }
            let entry = QueueEntry::Local(followup.id);
            let sending = self.followup_sending(followup.id);
            rows.push(QueueRow {
                key: queue_row_key("followup", &followup.id.to_le_bytes()),
                timing: if sending {
                    QueueTiming::Leaving
                } else if followup.restored == Some(update_held::Restored::Doubtful) {
                    QueueTiming::Check
                } else if self.disconnected && followup.until_connected {
                    QueueTiming::OnceConnected
                } else if self.followups_stopped && !self.snapshot.busy {
                    QueueTiming::Held
                } else if self.update_holds {
                    QueueTiming::AfterUpdate
                } else if let Some(kind) = self.followups_wait_for_access(&self.snapshot) {
                    if !self.access_wait_recovers_automatically(kind) {
                        QueueTiming::Held
                    } else if kind == chat::failure::FailureKind::NoAllowance {
                        QueueTiming::WithUsage
                    } else {
                        QueueTiming::WithSignIn
                    }
                } else if self.goes_on_after_limit() {
                    QueueTiming::WithUsage
                } else if self.provider_stopped() && !self.silently_parked() {
                    QueueTiming::OnceRunning
                } else if self.followups_wait_for_usage(&self.snapshot) {
                    QueueTiming::WithUsage
                } else if self.provider_stopped() {
                    QueueTiming::OnceRunning
                } else {
                    self.followups_after_stop().unwrap_or(QueueTiming::NextTurn)
                },
                text: followup.preview.as_str().into(),
                full: &followup.text,
                attachments: &followup.attachments,
                copy: copy(&followup.text, QueueCopy::Local(followup.id)),
                controls: vec![
                    control(
                        Icon::Edit,
                        "Take back to edit",
                        "Take back to edit",
                        Action::TakeBackQueued(target, Some(entry.clone())),
                        !sending && !transitioning,
                    ),
                    control(
                        Icon::Close,
                        "Remove from the queue",
                        "Remove from the queue",
                        Action::RemoveQueued(target, entry),
                        !sending && !transitioning,
                    ),
                ],
            });
        }
        // What others gave the agent is the reader's to drop but not to
        // change, and has no place in the order of what is.
        let own = rows.len();
        let own_wait = rows.iter().any(|row| row.timing.turn() == Some(1));
        for waiting in self.waiting_work.rows() {
            rows.push(QueueRow {
                key: queue_row_key("waiting", waiting.id.as_bytes()),
                timing: match waiting.waits {
                    For::Usage => QueueTiming::WithUsage,
                    For::Access => QueueTiming::ForAccess,
                    For::Newer => QueueTiming::ForNewer,
                    For::Slot => QueueTiming::ForSlot,
                    For::Turn if self.update_holds => QueueTiming::AfterUpdate,
                    For::Turn if waiting.after_person && own_wait => QueueTiming::AfterReader,
                    For::Turn if self.snapshot.stopping() && !waiting.by_cagents => {
                        QueueTiming::AfterStop
                    }
                    For::Turn if self.snapshot.busy => QueueTiming::NextTurn,
                    For::Turn => QueueTiming::Leaving,
                },
                text: waiting.line.as_str().into(),
                full: &waiting.text,
                attachments: &[],
                copy: None,
                controls: vec![control(
                    Icon::Close,
                    "Remove from the queue",
                    "Remove from the queue",
                    Action::RemoveWaitingWork(target, waiting.id),
                    !transitioning && !self.waiting_work.is_leaving(waiting.id),
                )],
            });
        }
        debug_assert_eq!(rows.is_empty(), self.queue_is_empty());
        if rows.is_empty() {
            return None;
        }
        let count = rows.len();
        let (label, status) = self.queue_heading();
        let status = status.filter(|_| own > 0);
        let send_now = self.send_now_control(transitioning, enter_sends, count, width);
        let padding = [step::GAP_XS, COMPOSER_TOOLBAR_PADDING];
        // On the composer's own surface, inside its one outline, set off
        // from the draft below by a single rule.
        let docked = |queue: Element<'a, Message>| {
            widget::column![
                widget::container(queue)
                    .padding(padding)
                    .width(Length::Fill),
                queue_hairline(),
            ]
            .width(Length::Fill)
            .into()
        };
        // One message is a line of its own: a heading over it would only
        // count to one.
        if count == 1 {
            let mut row = rows.pop()?;
            // Send now already sends it, with none to put it ahead of.
            if send_now.is_some() {
                row.controls
                    .retain(|control| !matches!(control.action, Action::Command(..)));
            }
            let status = match (row.timing, status) {
                (QueueTiming::Returning | QueueTiming::Unconfirmed(_), _) | (_, None) => {
                    row.timing.words().into()
                }
                (_, Some(status)) => queue_sentence(&status).into(),
            };
            let slot_reason = (own == 0)
                .then(|| {
                    self.waiting_work
                        .rows()
                        .first()
                        .and_then(|waiting| waiting.slots)
                        .and_then(|slots| slots.interrupted_note())
                        .map(Cow::Owned)
                })
                .flatten();
            let ends = QueueRowEnds {
                thumbnails: &self.thumbnails,
                place: None,
                status: Some(status),
                reason: self.send_now_waits().or(slot_reason),
                action: send_now,
                width,
            };
            return Some(docked(crate::interaction::keyed_list_rows(vec![(
                row.key,
                queue_row(row, ends),
            )])));
        }
        // "Sending…" is the one thing about the queue a reader can't see
        // from its rows. Beside messages that haven't gone it would read as
        // said of them, so their own rows say it then.
        let status = match (status, self.queue_sending()) {
            (Some(status), true) if !overdue && !status.ends_with("sending now…") => {
                Some(format!("{status} · Sending…"))
            }
            (None, true) => Some("Sending…".to_owned()),
            (status, _) => status,
        };
        let collapsed = self.queue_collapsed;
        // Folded, the queue still says when a message needs the reader: one
        // the agent never confirmed waits for a retry or a dismissal.
        let unconfirmed = rows
            .iter()
            .filter(|row| {
                matches!(
                    row.timing,
                    QueueTiming::Unconfirmed(commands::Standing::Unknown(_))
                )
            })
            .count();
        let status = match (collapsed && unconfirmed > 0, status) {
            (true, Some(status)) => Some(format!("{status} · {unconfirmed} not confirmed")),
            (true, None) => Some(format!("{unconfirmed} not confirmed")),
            (false, status) => status,
        };
        let heading = design::heading(format!("{count} {}", label.to_lowercase()))
            .wrapping(iced::widget::text::Wrapping::None);
        let reason = self.send_now_waits();
        // Folded, it still shows the message that goes first.
        let first = rows
            .iter()
            .min_by_key(|row| row.timing.turn().unwrap_or(u8::MAX));
        let next: Element<'a, Message> = match first.filter(|_| collapsed) {
            Some(row) => crate::ui_controls::fade_text(row.title().into_owned())
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .width(Length::Fill)
                .into(),
            None => iced::widget::Space::new().width(Length::Fill).into(),
        };
        let toggle = widget::button::custom(queue_columns(
            crate::ui_controls::passive_icon(
                if collapsed {
                    Icon::ChevronRight
                } else {
                    Icon::ChevronDown
                },
                design::COMPACT_ICON_SIZE,
            ),
            widget::row::with_children(vec![heading.into(), next])
                .spacing(space::M)
                .align_y(Alignment::Center),
        ))
        .name(if collapsed {
            "Show the queue"
        } else {
            "Hide the queue"
        })
        .description(match &reason {
            Some(reason) => format!("{}. {reason}", self.queue_title(count)),
            None => self.queue_title(count),
        })
        .class(crate::ui_controls::button::quiet_class())
        .padding(0)
        .width(Length::Fill)
        .height(design::DENSE_ROW_HEIGHT)
        .on_press(action(Action::ToggleQueue(target)));
        let mut header: Vec<Element<'a, Message>> = vec![toggle.into()];
        if let Some(status) = status {
            let status = queue_status(queue_sentence(&status), width);
            header.push(match reason {
                Some(reason) => crate::interaction::tooltip(status, reason),
                None => status.into(),
            });
        }
        header.extend(send_now);
        let header = widget::container(
            widget::row::with_children(header)
                .align_y(Alignment::Center)
                .spacing(step::GAP_S),
        )
        .center_y(Length::Fixed(design::ROW_HEIGHT))
        .padding(design::with_vertical_rail(iced::Padding::ZERO));
        let mut panel: Vec<Element<'a, Message>> = vec![header.into()];
        if !collapsed {
            // Messages that all go the same way are numbered in the order
            // they go, and the first says when. Where some join this turn
            // and others the next, their places would not be that order, so
            // each says when it goes instead. The first need not where the
            // heading already does. Others' messages each say when they go.
            let mut timings = rows
                .iter()
                .take(own)
                .map(|row| row.timing)
                .filter(|timing| timing.waits());
            let first = timings.next();
            let mixed = timings.any(|timing| Some(timing) != first);
            let send_now = self.send_now_standing();
            let heading_says = match first {
                _ if own < count => false,
                // The heading tells of the turn's own while one runs.
                Some(QueueTiming::Check) if self.snapshot.busy => false,
                Some(
                    QueueTiming::AfterUpdate
                    | QueueTiming::WithUsage
                    | QueueTiming::WithSignIn
                    | QueueTiming::OnceRunning
                    | QueueTiming::OnceConnected
                    | QueueTiming::WaitingForAnswer
                    | QueueTiming::Held
                    | QueueTiming::Check,
                ) => send_now != Some(chat::SendNow::Declined),
                // A stop decides what happens to them, whatever Send now did.
                Some(QueueTiming::AfterStop | QueueTiming::HeldByStop) => true,
                _ => send_now.is_some_and(chat::SendNow::in_flight),
            };
            let mut place = 0;
            let mut list: Vec<([u8; 32], Element<'a, Message>)> = Vec::with_capacity(rows.len());
            for (index, row) in rows.into_iter().enumerate() {
                let theirs = index >= own;
                let waits = row.timing.waits();
                place += usize::from(waits);
                let says = match row.timing {
                    _ if theirs => true,
                    QueueTiming::Unconfirmed(_) => true,
                    _ => waits && (mixed || (place == 1 && !heading_says)),
                };
                let slot_reason = theirs
                    .then(|| {
                        self.waiting_work
                            .rows()
                            .get(index - own)
                            .and_then(|waiting| waiting.slots)
                            .and_then(|slots| slots.interrupted_note())
                            .map(Cow::Owned)
                    })
                    .flatten();
                let ends = QueueRowEnds {
                    thumbnails: &self.thumbnails,
                    place: (waits && !mixed && !theirs && own > 1).then_some(place),
                    status: says.then(|| row.timing.words().into()),
                    reason: slot_reason,
                    action: None,
                    width,
                };
                list.push((row.key, queue_row(row, ends)));
            }
            // A row passing the list's foot fades out rather than being cut.
            // The rows keep the scrollbar's rail clear inside their own fill,
            // which spans the queue.
            panel.push(
                widget::container(crate::interaction::overflow_fade_y(
                    widget::scrollable(crate::interaction::keyed_list_rows(list))
                        .id(card_control_id(self.target.card, "chat-queue"))
                        .direction(iced::widget::scrollable::Direction::Vertical(
                            design::scrollbar(),
                        ))
                        .height(Length::Shrink),
                    design::raised,
                ))
                .max_height(QUEUE_CEILING)
                .into(),
            );
        }
        Some(docked(widget::column::with_children(panel).into()))
    }

    /// That the agent waits for an answer that can't be given here, with the
    /// one way out.
    pub(super) fn unshown_answer_notice(
        &self,
        transitioning: bool,
    ) -> Option<Element<'_, Message>> {
        if !self.waits_for_unshown_answer() {
            return None;
        }
        let target = self.target;
        let text = design::caption(
            "Antigravity is waiting for an answer cagents can't show. Stop it, then send your \
             message.",
        );
        let stop = crate::ui_controls::button::secondary("Stop")
            .compact()
            .id(card_control_id(target.card, "chat-unshown-answer-stop"))
            .name("Stop Antigravity")
            .on_press_maybe((!transitioning).then(|| action(Action::Interrupt(target))));
        Some(
            widget::container(
                crate::ui_controls::labeled_controls(text, vec![stop.into()])
                    .min_label(160.0)
                    .spacing(space::S)
                    .label_gap(space::M)
                    .stacked_gap(space::XS)
                    .stacked_align(iced::alignment::Horizontal::Left)
                    .stack_if_shorter(),
            )
            .padding([step::GAP_XS, COMPOSER_PADDING])
            .width(Length::Fill)
            .into(),
        )
    }

    /// Whether item `id`'s own Copy is saying what its copy did.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn copy_note_shown(&self, id: &str) -> bool {
        self.copy_state(id, None).is_telling()
    }

    pub(in crate::app::chat_ui) fn row_copy_note_shown(&self, item: &chat::Item) -> bool {
        self.row_copy_state(item, None).is_telling()
    }

    pub(in crate::app::chat_ui) fn message_copy(
        &self,
        item: &chat::Item,
    ) -> Element<'static, Message> {
        let state = self.row_copy_state(item, None);
        let mut controls = vec![small_icon(
            state.icon(),
            state.label("Copy this message"),
            if item.logical_copy_body().is_some()
                && !self
                    .coordination_for(item)
                    .is_some_and(|card| card.is_card())
            {
                Action::CopyMessage(
                    self.target,
                    self.row_target(item),
                    self.message_copy_source(item),
                )
            } else if let Some(source) = self.excerpted_output_source(item) {
                Action::CopyStep(self.target, self.row_target(item), CopyPart::Text, source)
            } else {
                Action::Copy(self.target, self.row_target(item), CopyPart::Text)
            },
        )];
        if self.offers_edit(item) {
            controls.push(small_icon(
                Icon::Edit,
                "Edit in new chat",
                Action::EditInNewChat(self.target, self.row_target(item)),
            ));
        }
        // What the copy did, beside the Copy that made it. It stands in for
        // the timestamp until it lapses.
        if let Some(said) = state.said() {
            controls.push(said);
        } else if let Some((at, stamp, full)) = self
            .presentation_cache()
            .get(self.cache_key(item))
            .and_then(|cached| cached.stamp.as_ref())
            && item.at == Some(*at)
        {
            controls.push(
                widget::tooltip(
                    design::caption(stamp.clone())
                        .class(cosmic::theme::Text::Custom(design::timeline_text)),
                    design::caption(full.clone()),
                    widget::tooltip::Position::Top,
                )
                .into(),
            );
        }
        widget::row::with_children(controls)
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center)
            .into()
    }

    /// [`Self::unconfirmed_controls`] for a message's row in the queue.
    fn unconfirmed_queue_controls(&self, key: chat::DeliveryKey, retry: bool) -> Vec<QueueControl> {
        let again = retry.then(|| QueueControl {
            icon: Icon::Refresh,
            label: "Send again. It could arrive twice.",
            entry: "Send again",
            words: Some("Send again"),
            action: Action::RetryUnconfirmed(self.target, key),
            enabled: true,
            disabled_reason: None,
        });
        again
            .into_iter()
            .chain([QueueControl {
                icon: Icon::Close,
                label: "Stop showing this. It may still arrive.",
                entry: "Stop showing this",
                words: None,
                action: Action::DismissUnconfirmed(self.target, key),
                enabled: true,
                disabled_reason: None,
            }])
            .collect()
    }

    /// What can be done about a message the agent never confirmed, sent
    /// under `key`: send a copy of it, where `retry` allows, or stop showing
    /// it.
    pub(super) fn unconfirmed_controls<'a>(
        &self,
        key: chat::DeliveryKey,
        retry: bool,
    ) -> Vec<Element<'a, Message>> {
        let mut controls = Vec::new();
        if retry {
            controls.push(
                crate::ui_controls::icon_button(
                    Icon::Refresh,
                    "Send again. It could arrive twice.",
                )
                .compact()
                .on_press(action(Action::RetryUnconfirmed(self.target, key)))
                .into(),
            );
        }
        controls.push(
            crate::ui_controls::icon_button(Icon::Close, "Stop showing this. It may still arrive.")
                .compact()
                .on_press(action(Action::DismissUnconfirmed(self.target, key)))
                .into(),
        );
        controls
    }

    /// A draft's first message while its conversation starts.
    ///
    /// It is drawn where it will be once sent, as the reader's own message,
    /// with what it is waiting on under it: sending it cleared the composer,
    /// and a message that vanished until the provider answered would read
    /// as lost.
    pub(super) fn queued_view(&self, queued: &Queued) -> Element<'static, Message> {
        let status = if let Some(hold) = &queued.admission {
            match hold.reason() {
                Some(reason) => LocalStatus::Held {
                    why: reason.text().to_owned(),
                    passes: reason.passes(),
                    control: reason.control(),
                },
                None => LocalStatus::Waiting(hold.waiting().to_owned()),
            }
        } else if self.is_draft() || !self.snapshot.ready {
            LocalStatus::Waiting(format!(
                "Starting {}…",
                family_label(self.session.launch.provider)
            ))
        } else {
            LocalStatus::Waiting("Sending…".to_owned())
        };
        // Until the message itself is on its way it can still be taken back,
        // to be edited or sent somewhere else.
        let sending = self
            .commands
            .iter()
            .any(|pending| pending.queued == Some(super::super::QueuedStep::Prompt));
        let take_back = (!sending).then_some(Action::CancelQueued(self.target));
        self.local_prompt_view(&queued.prompt, status, Some(take_back))
    }

    /// The held message `id`, sent to a chat whose agent comes up for it.
    pub(super) fn sent_ahead_view(
        &self,
        id: u64,
        local: &super::super::prompt::LocalPrompt,
    ) -> Element<'static, Message> {
        let provider = family_label(self.session.launch.provider);
        let status = if self.followup_sending(id) {
            "Sending…".to_owned()
        } else if self.disconnected {
            format!("Connecting to {provider}…")
        } else {
            format!("Starting {provider}…")
        };
        let take_back = (!self.followup_sending(id)).then_some(Action::TakeBackQueued(
            self.target,
            Some(QueueEntry::Local(id)),
        ));
        self.local_prompt_view(local, LocalStatus::Waiting(status), Some(take_back))
    }

    /// A message of the reader's this window holds until its conversation
    /// has it: a first message while its conversation starts, or one sent
    /// and not yet shown.
    ///
    /// It is drawn where it will be once sent, as the reader's own message,
    /// with what it is waiting on under it: sending it cleared the composer,
    /// and a message that vanished until the provider answered would read
    /// as lost. `take_back` offers to return it to the composer where that can
    /// be done, with what does it while it still can.
    pub(super) fn local_prompt_view(
        &self,
        local: &super::super::prompt::LocalPrompt,
        status: LocalStatus,
        take_back: Option<Option<Action>>,
    ) -> Element<'static, Message> {
        // One message is prepared at a time; another, rarely, reads plain
        // until its turn.
        let prepared = self
            .local_prompt()
            .filter(|shown| Arc::ptr_eq(&shown.source, &local.source))
            .and(local.presentation.prepared.as_ref());
        let logical =
            selectable_prose::Logical::new(selection::logical_identity("queued-prompt", &[2]), 0);
        let body: Element<'static, Message> = if let Some(prepared) = prepared {
            let text = &prepared.full;
            let settings =
                design::markdown_settings(&cosmic::theme::active(), design::text_transcript());
            if text.len() > 2048 {
                let flow = local.presentation.flow.markdown_entry(
                    logical.identity,
                    text.clone(),
                    settings.style,
                );
                selectable_prose::flow_source(
                    settings.text_size,
                    settings.style.font,
                    self.target,
                    None,
                    logical,
                    flow,
                )
            } else {
                selectable_prose::logical_text(
                    text.spans(settings.style),
                    settings.text_size,
                    settings.style.font,
                    self.target,
                    None,
                    logical,
                )
            }
        } else {
            widget::text(prompt::preview(local.text()).0)
                .font(design::chat_font())
                .size(design::text_transcript())
                .into()
        };
        let mut rows: Vec<Element<'static, Message>> = Vec::new();
        let quotes = prepared.map_or(&[][..], |prepared| prepared.quotes.as_slice());
        if !quotes.is_empty() {
            rows.push(sent_quotes(
                self.target,
                &format!("local-{}", local.source.id),
                "queued-prompt",
                quotes,
                None,
                self.open_local_quote
                    .and_then(|(source, index)| (source == local.source.id).then_some(index)),
                |index| Action::ToggleLocalQuote(self.target, local.source.id, index),
            ));
        }
        if !local.text().trim().is_empty()
            && !prepared.is_some_and(|prepared| prepared.only_quotes())
        {
            rows.push(user_bubble(body, false, false));
        }
        // Its attachments read as they did in the composer: an image by its
        // chip, a file by its name.
        if !local.attachments.is_empty() {
            rows.push(
                widget::row::with_children(
                    local
                        .attachments
                        .iter()
                        .map(|attachment| {
                            let title = attachment_title(attachment);
                            if is_image_attachment(attachment) {
                                let source =
                                    attachment_source(attachment).filter(|source| *source != title);
                                image_chip(
                                    self.thumbnails.handle(&attachment.path),
                                    title,
                                    source,
                                    step::GAP_S,
                                )
                            } else {
                                design::caption(title).into()
                            }
                        })
                        .collect::<Vec<_>>(),
                )
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(step::GAP_S)
                .into(),
            );
        }
        // A reason is a sentence, which can leave no room for its controls.
        let wraps = matches!(status, LocalStatus::Held { .. });
        let mut controls = Vec::new();
        let mut status: Vec<Element<'static, Message>> = match status {
            LocalStatus::Waiting(waiting) => vec![
                crate::ui_controls::activity_spinner(
                    f32::from(design::COMPACT_ICON_SIZE),
                    design::accent_color,
                ),
                design::caption(waiting)
                    .live(Live::Polite)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            ],
            LocalStatus::Held {
                why,
                passes,
                control,
            } => {
                let line: Element<'static, Message> = widget::row::with_children(vec![
                    if passes {
                        crate::ui_controls::activity_spinner(
                            f32::from(design::COMPACT_ICON_SIZE),
                            design::accent_color,
                        )
                    } else {
                        crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE)
                    },
                    design::caption(why)
                        .live(Live::Polite)
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into();
                std::iter::once(line).chain(control).collect()
            }
            LocalStatus::Sent => vec![
                design::caption("Sent")
                    .live(Live::Polite)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            ],
            LocalStatus::Unconfirmed(key, standing) => {
                let unknown = matches!(standing, commands::Standing::Unknown(_));
                controls =
                    self.unconfirmed_controls(key, standing == commands::Standing::Unknown(true));
                vec![crate::interaction::tooltip(
                    widget::row::with_children(vec![
                        if unknown {
                            crate::ui_controls::passive_icon(
                                Icon::Warning,
                                design::COMPACT_ICON_SIZE,
                            )
                        } else {
                            crate::ui_controls::activity_spinner(
                                f32::from(design::COMPACT_ICON_SIZE),
                                design::accent_color,
                            )
                        },
                        design::caption(unconfirmed_words(standing))
                            .live(Live::Polite)
                            .class(cosmic::theme::Text::Custom(if unknown {
                                design::warning_text
                            } else {
                                design::muted_text
                            }))
                            .into(),
                    ])
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                    unconfirmed_detail(standing),
                )]
            }
        };
        status.push(small_icon(
            Icon::Copy,
            // A message still to send is in the queue; one sent is the
            // reader's message like any other.
            if take_back.is_some() {
                "Copy queued message"
            } else {
                "Copy this message"
            },
            Action::CopyQueued(
                self.target,
                QueueCopy::Initial(Arc::downgrade(&local.source)),
            ),
        ));
        status.extend(controls);
        if let Some(press) = take_back {
            status.push(
                crate::ui_controls::icon_button(Icon::Undo, "Take the message back to edit it")
                    .compact()
                    .on_press_maybe(press.map(action))
                    .into(),
            );
        }
        let status = widget::row::with_children(status)
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center);
        rows.push(if wraps {
            status.wrap().align_x(Alignment::End).into()
        } else {
            status.into()
        });
        widget::column::with_children(rows)
            .spacing(step::GAP_XS)
            .align_x(Alignment::End)
            .width(Length::Fill)
            .into()
    }

    /// A user message's shown text, before its prepared form is ready: the
    /// text, whether it is an attachment, and whether it folds.
    pub(super) fn prompt_text(&self, item: &chat::Item) -> (String, bool, bool) {
        if let ItemContent::Image {
            reference: Some(reference),
            ..
        } = &item.content
        {
            return (reference.label(), true, false);
        }
        let attachment = matches!(item.content, ItemContent::Image { .. });
        let text = match &item.content {
            ItemContent::Text { text, .. } => Cow::Borrowed(text.as_str()),
            ItemContent::Image {
                path, description, ..
            } => Cow::Borrowed(Self::attachment_label(path, description)),
            content => turn::step_label(content),
        };
        if attachment {
            (text.into_owned(), true, false)
        } else {
            // Its quotes show with their chips once it is prepared.
            let (preview, long) = prompt::preview(quotes::parts(&text).1);
            (preview, false, long)
        }
    }

    /// The user's own message.
    ///
    /// Set on the accent wash and tucked to the right. That placement is what
    /// identifies the author without printing "You" above every message, and
    /// the narrower measure keeps a turn's opening findable when scrolling
    /// back.
    pub(super) fn prompt_view(&self, item: &chat::Item) -> Element<'static, Message> {
        let prepared = self.prepared_prompt(item);
        let attachment = matches!(item.content, ItemContent::Image { .. });
        let image_text = self
            .prepared_literal(item)
            .and_then(literal_content::Content::image_prompt);
        // Pending cold/replaced sources show only their own bounded prefix.
        // Full literal text and catalog authority wait for the exact worker DTO.
        let (fallback, attachment, pending_long) = if attachment {
            (String::new(), true, false)
        } else if prepared.is_some() {
            (String::new(), false, false)
        } else {
            self.prompt_text(item)
        };
        let long = prepared.map_or(pending_long, |prompt| prompt.long);
        let expanded = self.row_expanded(item);
        let quotes = prepared.map_or(&[][..], |prompt| prompt.quotes.as_slice());
        let wordless = prepared.is_some_and(|prompt| prompt.only_quotes());
        let logical =
            selectable_prose::Logical::new(selection::logical_identity(&item.id, &[2]), 0)
                .of(&item.id);
        let body: Element<'static, Message> = if attachment {
            if let Some(path) = item.content.attached_file() {
                // A file the agent was handed by its path, such as a
                // spreadsheet: it has no picture, so its chip names it and
                // its type, and where it is waits for the pointer.
                let name = Path::new(path).file_name().map_or_else(
                    || path.to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
                return self.attached_file_message(item, name, path.to_owned());
            }
            // Empty unowned paths also represent documents and refused image
            // receipts. Keep their descriptor instead of a generic read error.
            if let Some(cached) = self.presentation_cache().get(self.cache_key(item))
                && matches!(&item.content, ItemContent::Image { path, reference, .. }
                    if reference.is_some() || !path.is_empty())
            {
                self.image_preview(item, cached)
            } else {
                widget::row::with_children(vec![
                    widget::icon(Icon::Attachment.handle())
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                    if let Some(text) = image_text {
                        prose::paragraph(
                            design::markdown_settings(
                                &cosmic::theme::active(),
                                design::text_caption(),
                            ),
                            text,
                            self.target,
                            None,
                            Some(logical),
                            self.presentation_cache()
                                .get(self.cache_key(item))
                                .map(|cached| &cached.flow_cache),
                        )
                    } else if let ItemContent::Image {
                        reference: Some(reference),
                        ..
                    } = &item.content
                    {
                        design::caption(reference.label()).into()
                    } else {
                        design::caption("Loading attachment…").into()
                    },
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into()
            }
        } else {
            let text = if let Some(prompt) = prepared {
                let text = prompt.shown(expanded);
                let settings =
                    design::markdown_settings(&cosmic::theme::active(), design::text_transcript());
                if text.len() > 2048 {
                    let flow = self.presentation_cache()[self.cache_key(item)]
                        .flow_cache
                        .markdown_entry(logical.identity, text.clone(), settings.style);
                    selectable_prose::flow_source(
                        settings.text_size,
                        settings.style.font,
                        self.target,
                        self.find.as_deref(),
                        logical,
                        flow,
                    )
                } else {
                    selectable_prose::logical_text(
                        text.spans(settings.style),
                        settings.text_size,
                        settings.style.font,
                        self.target,
                        self.find.as_deref(),
                        logical,
                    )
                }
            } else {
                // This bounded nonselectable preview cannot certify a full
                // source/catalog before preparation accepts the current Item.
                widget::text(fallback)
                    .font(design::chat_font())
                    .size(design::text_transcript())
                    .into()
            };
            if long {
                widget::column::with_children(vec![
                    text,
                    disclosure::row(
                        if expanded { "Show less" } else { "Show more" }.to_owned(),
                        if expanded { "Show less" } else { "Show more" }.into(),
                        Icon::Chat,
                        None,
                        None,
                        Some(expanded),
                        Some(Action::Toggle(self.target, self.row_target(item))),
                    ),
                ])
                .spacing(step::GAP_S)
                .into()
            } else {
                text
            }
        };
        let message = if wordless {
            None
        } else {
            Some(user_bubble(body, attachment, long))
        };
        let quotes = (!quotes.is_empty()).then(|| {
            sent_quotes(
                self.target,
                &item.id,
                &item.id,
                quotes,
                self.find.as_deref(),
                self.open_quote(item),
                |index| {
                    Action::Unfold(
                        self.target,
                        self.row_target(item),
                        prompt::quote_part(index),
                    )
                },
            )
        });
        let message = match (quotes, message) {
            (None, Some(message)) => message,
            (quotes, message) => {
                widget::column::with_children(quotes.into_iter().chain(message).collect::<Vec<_>>())
                    .spacing(step::GAP_XS)
                    .align_x(Alignment::End)
                    .into()
            }
        };
        widget::container(message_actions(
            message,
            self.message_copy(item),
            prompt_actions(long),
            self.row_copy_note_shown(item),
        ))
        .align_x(Alignment::End)
        .width(Length::Fill)
        .into()
    }

    fn attached_file_chip(
        &self,
        item: &chat::Item,
        name: String,
        path: String,
    ) -> Element<'static, Message> {
        let open = crate::interaction::a11y_target(
            widget::button::custom(file_chip_face(&name, step::GAP_S))
                .name(name)
                .class(crate::ui_controls::sunken_control_style())
                .padding(0)
                .on_press(action(Action::OpenAttachedFile(
                    self.target,
                    self.row_target(item),
                ))),
        );
        crate::interaction::tooltip(crate::ui_controls::owned(self.row_target(item), open), path)
    }

    /// A file the reader attached that the provider was handed by its path,
    /// as its chip, where the reader's own messages are; its path shows on
    /// hover. The chip opens the file with the application the system
    /// opens it with.
    pub(super) fn attached_file_message(
        &self,
        item: &chat::Item,
        name: String,
        path: String,
    ) -> Element<'static, Message> {
        let chip = self.attached_file_chip(item, name, path);
        widget::container(message_actions(
            chip,
            self.message_copy(item),
            prompt_actions(false),
            self.row_copy_note_shown(item),
        ))
        .align_x(Alignment::End)
        .width(Length::Fill)
        .into()
    }

    /// Consecutive files the reader attached to one message, laid out in a
    /// wrapping grid like the composer's so many files stay compact while each
    /// chip remains a button that opens its file.
    pub(super) fn attached_files_group(&self, files: &[&chat::Item]) -> Element<'static, Message> {
        let chips: Vec<_> = files
            .iter()
            .filter_map(|item| {
                let path = item.content.attached_file()?;
                let name = Path::new(path).file_name().map_or_else(
                    || path.to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
                Some(self.attached_file_chip(item, name, path.to_owned()))
            })
            .collect();
        let grid = widget::container(
            widget::row::with_children(chips)
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(step::GAP_S),
        )
        .max_width(PROMPT_MEASURE);
        widget::container(grid)
            .align_x(Alignment::End)
            .width(Length::Fill)
            .into()
    }

    /// A delivery's heading as the person reads it, which its row, tooltip
    /// and Copy all say. A summary that only repeats the body is left out.
    /// A sender the provider addresses only by a task or agent ID, with no
    /// summary to describe it, is named as this conversation lists that
    /// agent, or else as another agent: the ID itself means nothing to the
    /// person and is never shown. One whose address is a name, as Oh My Pi's
    /// are, comes named by it and goes by that where it isn't listed.
    pub(in crate::app::chat_ui) fn delivery_heading(
        &self,
        kind: chat::DeliveryKind,
        from: &str,
        sender: &str,
        summary: &str,
        body: &str,
    ) -> String {
        let summary = if !body.is_empty() && body.trim() == summary.trim() {
            ""
        } else {
            summary
        };
        if (from.is_empty() || from == sender) && summary.is_empty() && !sender.is_empty() {
            let name = self.listed_agent_name(sender);
            return chat::delivery_heading(kind, name.as_deref().unwrap_or(from), "", "");
        }
        chat::delivery_heading(kind, from, sender, summary)
    }

    /// The whole heading of the delivery `item`, whose `notice` is prepared if
    /// it is one: why its turn stopped, or what the delivery says of itself.
    fn delivery_heading_text(
        &self,
        item: &chat::Item,
        notice: Option<&literal_content::NoticeData>,
    ) -> String {
        if let Some(caption) = self.stopped_turn_caption(item) {
            return caption.into_owned();
        }
        match (&item.content, notice) {
            (_, Some(notice)) => notice.summary.plain().to_string(),
            (
                ItemContent::Delivery {
                    kind,
                    from,
                    sender,
                    summary,
                    body,
                },
                None,
            ) => {
                let heading = self.delivery_heading(*kind, from, sender, summary, body);
                if self.starts_chat(item) {
                    beginning::opening_heading(heading)
                } else {
                    heading
                }
            }
            _ => String::new(),
        }
    }

    /// Lists for selection what `delivery_view` draws of an opened delivery's
    /// heading above its body.
    pub(super) fn select_delivery_heading(
        &self,
        builder: &mut selection::Source,
        item: &chat::Item,
    ) {
        let ItemContent::Delivery { body, .. } = &item.content else {
            return;
        };
        // A compaction's divider draws its body alone.
        if step::is_compaction_notice(&item.content) || !self.row_expanded(item) {
            return;
        }
        let notice = self
            .prepared_literal(item)
            .and_then(literal_content::Content::notice);
        let heading = self.delivery_heading_text(item, notice);
        let (first, remainder) = delivery_heading_lines(&heading);
        if delivery_has_body(notice, body, remainder) {
            for (place, text) in delivery_heading_detail(first, remainder) {
                builder.plain(&item.id, &place, text.into());
            }
        }
    }

    /// How a delivery's one line reads: its title, the outcome its badge
    /// gives, whether that is a failure, its glyph and the whole heading for
    /// its tooltip and accessible name. `first` is the heading's first line.
    ///
    /// Only explicit command and report outcomes are errors; a peer's prose
    /// mentioning a failure is ordinary delivered content. A report from an
    /// agent this conversation lists says how the agent stands now, as its
    /// row and tab do, so that a report it sent before it went on waiting for
    /// its own work, or that a later run settled otherwise, contradicts
    /// neither.
    pub(super) fn delivery_outcome<'a>(
        &self,
        kind: chat::DeliveryKind,
        monitor: bool,
        stopped: bool,
        from: &str,
        sender: &str,
        first: &'a str,
        heading: &str,
    ) -> DeliveryOutcome<'a> {
        let notice = kind == chat::DeliveryKind::Notice && !monitor;
        let command = notice.then(|| turn::command_outcome(first)).flatten();
        // An agent that ended with nothing to report, or whose result is
        // shown elsewhere, arrives as a notice under a report's heading, and
        // reads as one. A monitor's event is not a report, whatever it says.
        let report = match kind {
            chat::DeliveryKind::Report => true,
            chat::DeliveryKind::Notice => notice && command.is_none(),
            _ => false,
        }
        .then(|| delivery_report_outcome(from, first))
        .flatten();
        let agent = report
            .and_then(|_| (!sender.is_empty()).then(|| self.subagent(sender)))
            .flatten();
        let failed = match agent {
            Some(agent) => agent.status == chat::ToolStatus::Failed,
            None => {
                (notice && delivery_command_failed(heading))
                    || report.is_some_and(|(_, outcome)| outcome == "failed")
            }
        };
        // Where a turn was stopped is marked as other stopped work is, by a
        // still mark unlike the Stop control. A report keeps its kind's
        // glyph, and says how its agent stands beside its time.
        let glyph = if failed {
            Icon::Error
        } else if stopped {
            Icon::Ended
        } else if notice && turn::command_outcome(heading).is_some() {
            Icon::Terminal
        } else if kind == chat::DeliveryKind::Notice && report.is_none() {
            // An agent's notice reads as its report, under a report's glyph.
            Icon::Attention
        } else {
            Icon::Chat
        };
        let (title, outcome) = match (command, report, agent) {
            (Some((title, outcome)), ..) => (title, Some(Cow::Borrowed(outcome))),
            (None, Some((title, _)), Some(agent)) => (
                title,
                Some(Cow::Owned(lowercase_initial(
                    self.native_child_status(agent),
                ))),
            ),
            (None, Some((title, outcome)), None) => (title, Some(Cow::Borrowed(outcome))),
            (None, None, _) => (first, None),
        };
        let (mark, detail) = match (command, report, agent) {
            (Some((_, outcome)), ..) => command_mark(outcome),
            (None, _, Some(agent)) => agent_mark(agent, self.agent_work.get(&agent.id)),
            (None, Some((_, "finished")), None) => (Some(disclosure::Mark::Finished), None),
            (None, Some((_, "was stopped")), None) => (Some(disclosure::Mark::Stopped), None),
            _ => (None, None),
        };
        // Its tooltip and accessible name say it in the same words, and keep
        // what the report said where the agent has since moved on.
        let heading = match (agent, report, &outcome) {
            (Some(_), Some((_, reported)), Some(now)) => {
                let rest = &heading[first.len()..];
                // "was stopped" reads as it was said; "finished" was reported.
                let word = reported.strip_prefix("was ");
                if word.unwrap_or(reported) == now {
                    format!("{title} {now}{rest}")
                } else if word.is_some() {
                    format!("{title} {reported} · now {now}{rest}")
                } else {
                    format!("{title} reported {reported} · now {now}{rest}")
                }
            }
            _ => heading.to_owned(),
        };
        DeliveryOutcome {
            title,
            outcome,
            failed,
            glyph,
            mark,
            detail,
            heading,
            report: report.is_some(),
        }
    }

    /// A delivery stays at the point where it prompted the next reply. The
    /// one-line disclosure names its source or outcome; literal notice output
    /// and full reports are available on demand.
    pub(super) fn delivery_view(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = &item.content
        else {
            return self.prompt_view(item);
        };
        if step::is_compaction_notice(&item.content) {
            return self.compaction_divider_view(item, cached, settings);
        }
        let expanded = self.row_expanded(item);
        let notice = if *kind == chat::DeliveryKind::Notice {
            let Some(notice) = self
                .prepared_literal(item)
                .and_then(literal_content::Content::notice)
            else {
                return design::caption("Loading notice…").into();
            };
            Some(notice)
        } else {
            None
        };
        let stopped = self.stopped_turn_caption(item);
        let heading = self.delivery_heading_text(item, notice);
        let (first, remainder) = delivery_heading_lines(&heading);
        let monitor = delivery_monitor(*kind, summary);
        let has_body = delivery_has_body(notice, body, remainder);
        let DeliveryOutcome {
            title,
            outcome: _,
            failed,
            glyph,
            mark,
            detail,
            mut heading,
            report,
        } = self.delivery_outcome(
            *kind,
            monitor,
            stopped.is_some(),
            from,
            sender,
            first,
            &heading,
        );
        let request = cagents::agent_execution::mailbox::asks_permission(*kind, sender, summary);
        // The start of the task the chat was started with, which the row has
        // more room for than for a long name before it.
        let task =
            (cached.message_preview.as_deref()).filter(|_| !expanded && self.starts_chat(item));
        // An agent's report is told by its glyph and outcome, so its row
        // names the agent as every row of the timeline does, in the row's
        // own words, without the "Agent" and quotes the provider's heading
        // wraps it in.
        let headline = match report
            .then(|| delivery_report_name(title, &mut heading))
            .flatten()
        {
            // And then the start of what it reported, as a message's row
            // goes on to what was said, until it opens beneath the row.
            Some(name) => disclosure::Headline::Line {
                text: match cached.message_preview.as_deref() {
                    Some(preview) if !expanded && stopped.is_none() => {
                        format!("{name}: {preview}")
                    }
                    _ => name.clone(),
                },
                kept: name,
            },
            None => match (request, task) {
                (Some(asked), _) => disclosure::Headline::Request {
                    from: chat::delivery_sender(from, sender),
                    asked: asked.chars().take(DELIVERY_TITLE_CHARS).collect(),
                },
                (None, Some(task)) => {
                    let kept = beginning::short_opening(title);
                    disclosure::Headline::Line {
                        text: format!("{kept}: {task}"),
                        kept,
                    }
                }
                // Open, the message itself is beneath its row.
                (None, None) => (stopped.is_none() && remainder.is_empty() && !expanded)
                    .then(|| {
                        delivery_message_line(
                            *kind,
                            title,
                            summary,
                            body,
                            cached.message_preview.as_deref(),
                        )
                    })
                    .flatten()
                    .unwrap_or_else(|| {
                        disclosure::Headline::Text(
                            title.chars().take(DELIVERY_TITLE_CHARS).collect(),
                        )
                    }),
            },
        };
        let disclosure = delivery_opens(
            has_body,
            monitor,
            notice.is_some_and(|notice| notice.body.long),
        );
        // An agent's report counts the agent's time, as a step's row does.
        let elapsed = report
            .then(|| self.subagent(sender))
            .flatten()
            .and_then(|agent| agent_elapsed(agent, &self.shared_source_clock))
            // A request says when it came, to be found by it.
            .or_else(|| request.and_then(|_| request_time(item)));
        // The row's name says what the row shows, the start of what was
        // said too.
        let previewed = match &headline {
            disclosure::Headline::Line { text, kept } if text != kept => {
                cached.message_preview.as_deref()
            }
            _ => None,
        };
        let told = match previewed {
            Some(preview) => format!("{heading}: {preview}"),
            None => heading.clone(),
        };
        let named = match elapsed.as_ref().and_then(disclosure::Elapsed::static_text) {
            Some(elapsed) => format!("{told} · {elapsed}"),
            None => told,
        };
        let trailing = disclosure::Trailing {
            detail,
            mark,
            elapsed,
        };
        let room = Room::new(disclosure::HEADER_LABEL_LEFT, 0.0);
        let heading_row = disclosure::row_full(
            headline,
            if disclosure {
                format!(
                    "{} delivery details: {named}",
                    if expanded { "Hide" } else { "Show" }
                )
            } else {
                named
            },
            glyph,
            failed.then_some(chat::ToolStatus::Failed.into()),
            trailing,
            None,
            disclosure.then_some(expanded),
            disclosure.then(|| Action::Toggle(self.target, self.row_target(item))),
            disclosure::HeaderAction::Within(room.clone()),
        );
        let heading_row = crate::interaction::tooltip(heading_row, heading.clone());
        let mut rows = Vec::new();
        if (expanded || monitor) && has_body {
            // The way into the session that sent it, as a sent message's
            // detail holds the way into whom it went to.
            if expanded && let Some(session) = delivery_sender_session(*kind, sender) {
                let name = if from.is_empty() {
                    session
                } else {
                    from.as_str()
                };
                rows.push(
                    widget::row::with_children([
                        widget::Space::new().width(Length::Fill).into(),
                        crate::ui_controls::button::link(
                            crate::ui_controls::fade_text(format!("Open {name}")).limit(
                                "Open ".len() + super::super::coordination::OPEN_LABEL_CHARS,
                            ),
                        )
                        .name(super::super::coordination::open_name(name))
                        .on_press(action(Action::OpenSession(session.to_owned())))
                        .into(),
                    ])
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .into(),
                );
            }
            if expanded {
                rows.extend(
                    delivery_heading_detail(first, remainder).map(|(place, text)| {
                        selectable_prose::logical_text(
                            vec![iced::widget::text::Span::new(text.to_owned())].into(),
                            design::text_caption().into(),
                            design::chat_font(),
                            self.target,
                            self.find.as_deref(),
                            selectable_prose::Logical::new(
                                selection::logical_identity(&item.id, &place),
                                0,
                            )
                            .of(&item.id),
                        )
                    }),
                );
            }
            let detail = if notice.is_some() {
                literal_content::notice_body(self, item, cached, settings, None)
            } else {
                prose::view_on(
                    cached,
                    settings,
                    self.target,
                    self.find.as_deref(),
                    design::raised,
                )
            };
            rows.push(
                widget::container(detail)
                    .padding([0, step::GAP_M as u16])
                    .into(),
            );
        }
        // Like a step or a thought, a delivery that opens is a line of the
        // timeline until its detail is open. Open, or when it has nothing to
        // open, the whole message, its row included, carries the message's
        // actions, so hovering the row shows them: beneath the detail within
        // its card, or else at the end of the row's words, clear of the row
        // that follows.
        debug_assert_eq!(
            !rows.is_empty(),
            (expanded || monitor) && has_body,
            "delivery_actions mirrors the detail drawn here"
        );
        let body: Element<'static, Message> = if !delivery_actions(
            has_body,
            monitor,
            notice.is_some_and(|notice| notice.body.long),
            expanded,
        ) {
            step::expanded_row_container(heading_row, false)
        } else {
            let show_surface = expanded && has_body;
            let mut column_rows = vec![heading_row];
            if show_surface {
                column_rows.push(step::hairline_divider());
                column_rows.push(
                    widget::container(
                        widget::column::with_children(rows)
                            .spacing(step::GAP_XS)
                            .width(Length::Fill),
                    )
                    .padding(iced::Padding::from([step::GAP_S, 0.0]))
                    .width(Length::Fill)
                    .into(),
                );
            } else {
                column_rows.extend(rows);
            }
            let message = widget::column::with_children(column_rows).into();
            let copy = self.message_copy(item);
            let pinned = self.row_copy_note_shown(item);
            let message = if show_surface {
                widget::container(message_actions(message, copy, Alignment::Start, pinned))
                    .padding(iced::Padding::ZERO.bottom(step::DETAIL_FOOT))
                    .into()
            } else {
                row_actions(message, copy, room, pinned)
            };
            step::expanded_row_container(message, show_surface)
        };
        // The answer is kept on the computer the chat runs on.
        let offered =
            cagents_project_trust::payer::offered(item).filter(|_| !crate::device::is_remote());
        let body = match offered {
            Some((project, entry)) => {
                let answer = Action::UseProjectPayer(project.to_owned(), entry.to_owned());
                let offer = widget::button::link("Use it in this project");
                widget::column::with_children([body, offer.on_press(action(answer)).into()]).into()
            }
            None => body,
        };
        widget::container(body)
            .max_width(design::READABLE_MEASURE)
            .width(Length::Fill)
            .into()
    }

    /// Whether a delivered message draws its actions, and so reserves the
    /// room for them beneath it: while its detail is shown, or always when
    /// it has no detail to open, as a message does.
    pub(super) fn delivery_carries_actions(&self, item: &chat::Item) -> bool {
        let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = &item.content
        else {
            return false;
        };
        let monitor = delivery_monitor(*kind, summary);
        let (has_body, long) = if *kind == chat::DeliveryKind::Notice {
            // Drawn as loading, without actions, until it is prepared.
            let Some(notice) = self
                .prepared_literal(item)
                .and_then(literal_content::Content::notice)
            else {
                return false;
            };
            (delivery_has_body(Some(notice), body, ""), notice.body.long)
        } else {
            let heading = self.delivery_heading(*kind, from, sender, summary, body);
            let (_, remainder) = delivery_heading_lines(&heading);
            (delivery_has_body(None, body, remainder), false)
        };
        delivery_actions(has_body, monitor, long, self.row_expanded(item))
    }

    pub(super) fn kept_child_prose<'a>(
        &'a self,
        index: usize,
        item: &'a chat::Item,
        cached: &'a CachedItem,
        revision: u64,
        settings: markdown::Settings,
    ) -> Element<'a, Message> {
        use std::hash::{Hash, Hasher};
        let mut fingerprint = crate::fingerprint::hasher();
        revision.hash(&mut fingerprint);
        prose::appearance(&settings).hash(&mut fingerprint);
        self.message_copy_source(item)
            .map(|source| (source.cache, source.token, source.revision, source.bytes))
            .hash(&mut fingerprint);
        retained::kept(fingerprint.finish(), move || {
            self.text_view(index, item, cached, turn::slot_of(item), settings)
        })
    }

    /// A text item in its slot, as an element that owns what it draws.
    /// `index` is the item's place in the transcript it is drawn from.
    pub(super) fn text_view(
        &self,
        index: usize,
        item: &chat::Item,
        cached: &CachedItem,
        slot: turn::Slot,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        #[cfg(test)]
        TEXT_VIEWS.with(|built| built.set(built.get() + 1));
        let target = self.target;
        let prose_actions = |body| {
            let (items, working) = self.shown_items();
            let place = if self.prose_continues(index, slot) {
                // What follows is the same message, whose words begin at the
                // start of the line.
                Some(hover::Place::Beneath(Alignment::End))
            } else if Self::stops_at(items, index, slot, working) {
                // Where reading it ends, in the room its row leaves.
                Some(hover::Place::BeneathStart(MESSAGE_ACTION_INSET))
            } else {
                None
            };
            // Pointing anywhere along a line of an answer points at it, not
            // only at the words of a short one.
            let (body, place) = match place {
                Some(place) => (widget::container(body).width(Length::Fill).into(), place),
                None => (body, hover::Place::Beside),
            };
            // Hovering reveals the copy and timestamp overlay cleanly without
            // keeping a persistent always-on copy icon or reserving dead air.
            // It leaves the words beneath, which are read next, uncovered.
            message_actions(
                body,
                self.message_copy(item),
                place,
                self.row_copy_note_shown(item),
            )
        };
        if slot == turn::Slot::Commentary {
            // Notes written between steps are the agent speaking to the
            // reader, as its answer is, so they keep the answer's ink; it is
            // the timeline of what it did around them that recedes.
            return widget::container(prose_actions(prose::view(
                cached,
                settings,
                self.target,
                self.find.as_deref(),
            )))
            .max_width(design::READABLE_MEASURE)
            .width(Length::Fill)
            .into();
        }
        if slot == turn::Slot::Thinking {
            let (items, busy, finished_at) = self
                .selected_subagent
                .as_ref()
                .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id))
                .map_or(
                    (
                        self.snapshot.items.as_slice(),
                        self.snapshot.busy && !self.snapshot.has_later,
                        self.snapshot
                            .finished_at
                            .filter(|_| !self.snapshot.has_later),
                    ),
                    |agent| (agent.items.as_slice(), agent.is_running(), None),
                );
            debug_assert!(
                items.get(index).is_none_or(|at| at.id == item.id),
                "a thought is drawn at its own position in its stream"
            );
            let finished = reasoning_finished(items, busy, index);
            let preview = cached.reasoning.as_ref();
            let has_text = preview.is_some_and(|preview| !preview.first.is_empty());
            let expanded = has_text && self.row_expanded(item);
            let mut elapsed = reasoning_elapsed(items, index, finished, finished_at);
            let since = item.started_at.filter(|_| !finished);
            // A closed row names the thought by its text. An open one shows
            // that text beneath, once, so its header names it as a row with
            // nothing to read does.
            let label = if has_text && !expanded {
                let preview = preview.expect("reasoning text has a prepared preview");
                if finished {
                    &preview.first
                } else {
                    &preview.latest
                }
                .clone()
            } else if finished {
                // With no text to name it, the duration completes the
                // sentence rather than standing apart from it.
                match elapsed.take() {
                    Some(elapsed) => format!("Thought for {elapsed}"),
                    None => "Thought process".to_owned(),
                }
            } else {
                "Thinking".to_owned()
            };
            // Open or closed, the row's name says what the thought is about.
            let topic = preview.filter(|_| has_text).map(|preview| {
                if finished {
                    &preview.first
                } else {
                    &preview.latest
                }
            });
            let name = format!("Reasoning: {}", topic.unwrap_or(&label));
            let header = disclosure::row(
                label,
                name,
                Icon::Reasoning,
                (!finished).then_some(chat::ToolStatus::Running.into()),
                since
                    .map(|start_ms| disclosure::Elapsed::live(start_ms, self.shared_source_clock()))
                    .or_else(|| elapsed.map(disclosure::Elapsed::Static)),
                has_text.then_some(expanded),
                has_text.then(|| Action::Toggle(target, self.row_target(item))),
            );
            let mut rows = vec![header];
            if expanded {
                rows.push(step::hairline_divider());
                rows.push(
                    widget::container(message_actions(
                        prose::view_on(
                            cached,
                            settings,
                            target,
                            self.find.as_deref(),
                            design::raised,
                        ),
                        self.message_copy(item),
                        Alignment::Start,
                        self.row_copy_note_shown(item),
                    ))
                    .padding(
                        iced::Padding::from([step::GAP_S, step::GAP_M]).bottom(step::DETAIL_FOOT),
                    )
                    .max_width(design::READABLE_MEASURE)
                    .into(),
                );
            }
            let message = widget::container(widget::column::with_children(rows))
                .width(Length::Fill)
                .class(cosmic::theme::Container::custom(move |theme| {
                    widget::container::Style {
                        background: expanded.then(|| design::raised(theme).into()),
                        text_color: Some(design::timeline_color(theme)),
                        border: if expanded {
                            iced::Border {
                                color: design::hairline(theme),
                                width: design::BORDER_WIDTH,
                                radius: design::RADIUS_M.into(),
                            }
                        } else {
                            iced::Border::default()
                        },
                        ..Default::default()
                    }
                }))
                .into();
            return message;
        }
        // The answer is bare prose on the pane's own surface. Wrapping it in
        // a panel would put a frame around the one thing the reader came for,
        // and would make it look like just another block.
        widget::container(prose_actions(prose::view(
            cached,
            settings,
            self.target,
            self.find.as_deref(),
        )))
        .max_width(design::READABLE_MEASURE)
        .width(Length::Fill)
        .into()
    }
}
