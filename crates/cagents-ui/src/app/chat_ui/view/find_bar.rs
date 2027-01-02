//! Find's bar above the transcript: the text, which match the reader is at in
//! a message and which message that is, of how many, and, where a search
//! leaves something out, a line saying so.
//! The matches are listed under it, newest first, so that down is always to
//! an older one.
use super::*;
use find_navigation::{
    Place, Spoken,
    whole::{Held, Missing},
};

/// Below this width of the pane the bar gives the count in figures only.
const ROOMY: f32 = 560.0;

/// Minimum width of a non-empty match count in roomy panes so the input right
/// border and inline Clear button stay anchored across `"Searching…"`,
/// `"No matches"`, and typical `"1 of 4 in message 1 of 2"` counts without
/// clipping longer counts.
const ROOMY_COUNT_FLOOR: f32 = 152.0;

impl Runtime {
    pub(super) fn find_bar(
        &self,
        width: f32,
        transitioning: bool,
        recovery_blocked: bool,
    ) -> Option<Element<'_, Message>> {
        let query = self.find_input_text()?;
        let target = self.target;
        // Enter and Escape are answered by the field that holds the keyboard,
        // however it got there: a click, Ctrl+F or the Previous and Next
        // buttons handing it back.
        let mut field = crate::ui_controls::field::search("Find in chat", query)
            .id(card_control_id(target.card, "chat-find"))
            .on_input(move |query| action(Action::FindInput(target, query)))
            .width(Length::Fill);
        if !query.is_empty() {
            field = field.trailing_icon(crate::ui_controls::field::clear(action(
                Action::FindInput(target, String::new()),
            )));
        }
        if self.find_list().is_some() {
            field = field.combobox(find_list::list_id(target.card), self.find_active_row());
        }
        let field = crate::interaction::focused_key(field, move |event| {
            let keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modifiers,
                ..
            } = event
            else {
                return None;
            };
            let chord = modifiers.control() || modifiers.alt() || modifiers.logo();
            Some(action(match key {
                keyboard::key::Named::Escape => Action::LeaveFind(target),
                _ if chord => return None,
                keyboard::key::Named::Enter if modifiers.shift() => Action::FindNext(target, true),
                keyboard::key::Named::Enter => Action::FindEnter(target),
                _ if modifiers.shift() => return None,
                keyboard::key::Named::ArrowUp => Action::FindArrow(target, true),
                keyboard::key::Named::ArrowDown => Action::FindArrow(target, false),
                _ => return None,
            }))
        });
        let roomy = width >= ROOMY;
        let count = self.find_counted(roomy);
        let whole = &self.find_navigation.whole;
        let has_matches = self.find_error().is_none()
            && (!whole.is_empty()
                || whole.count().is_some_and(|(_, len)| len > 0)
                || whole.more().is_some());
        let mut bar_cells = vec![field];
        if !count.is_empty() {
            let label = crate::interaction::tooltip(
                design::caption(count)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .align_x(Alignment::End),
                self.find_count_tip(),
            );
            let count_cell: Element<'_, Message> = if roomy {
                // `Length::Shrink` keeps `size_hint().is_void()` false so
                // `Column::push` retains the strut while resolving it to
                // `(ROOMY_COUNT_FLOOR, 0.0)` — giving a true min-width without
                // clipping longer counts and keeping Clear anchored while typing.
                widget::column::with_children(vec![
                    widget::Space::new()
                        .width(ROOMY_COUNT_FLOOR)
                        .height(Length::Shrink)
                        .into(),
                    label,
                ])
                .align_x(Alignment::End)
                .into()
            } else {
                label
            };
            bar_cells.push(
                widget::container(count_cell)
                    .padding(iced::Padding::ZERO.left(step::GAP_S))
                    .into(),
            );
        }
        bar_cells.extend([
            crate::ui_controls::icon_button(Icon::ChevronUp, crate::interaction::find_tips::up())
                .dense()
                .on_press_maybe(has_matches.then(|| action(Action::FindNext(target, true))))
                .into(),
            crate::ui_controls::icon_button(
                Icon::ChevronDown,
                crate::interaction::find_tips::down(),
            )
            .dense()
            .on_press_maybe(has_matches.then(|| action(Action::FindNext(target, false))))
            .into(),
            crate::ui_controls::icon_button(
                Icon::Close,
                crate::interaction::find_tips::close_here(),
            )
            .dense()
            .on_press(action(Action::CloseFind(target)))
            .into(),
        ]);
        let bar = widget::row::with_children(bar_cells)
            .align_y(Alignment::Center)
            .spacing(step::GAP_XS);
        let Some((says, offers)) = self.find_note_with(transitioning, recovery_blocked) else {
            return Some(bar.into());
        };
        let mut note = vec![design::caption(says).width(Length::Fill).into()];
        note.extend(offers.map(|(label, press)| {
            crate::ui_controls::button::quiet(label)
                .on_press(action(press))
                .into()
        }));
        let note = widget::row::with_children(note)
            .align_y(Alignment::Center)
            .spacing(step::GAP_S);
        Some(
            widget::column::with_children(vec![bar.into(), note.into()])
                .spacing(step::GAP_S)
                .into(),
        )
    }

    /// Which match the reader is at in a message or step that holds several, and
    /// which of those that hold the text it is, of how many in the whole
    /// conversation.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn find_count(&self) -> String {
        self.find_counted(true)
    }
    /// The same, in figures only where the pane isn't `roomy`.
    pub(in crate::app::chat_ui) fn find_counted(&self, roomy: bool) -> String {
        if self.find_navigation.draft.is_some() {
            return "Searching…".to_owned();
        }
        let whole = &self.find_navigation.whole;
        if self.find.as_ref().is_none_or(|query| query.is_empty()) || self.find_error().is_some() {
            return String::new();
        }
        // Commands and steps are no messages.
        let row = if whole.apart().1 > 0 && whole.more().is_none() {
            "result"
        } else {
            "message"
        };
        let (rank, len) = match whole.count() {
            None => return "Searching…".to_owned(),
            Some((_, 0)) if whole.more().is_some() => return "0 in messages".to_owned(),
            Some((_, 0)) => return "No matches".to_owned(),
            Some((None, 1)) => return format!("1 {row}"),
            Some((None, len)) => return format!("{len} {row}s"),
            Some((Some(rank), len)) => (rank, len),
        };
        match (self.find_here(), roomy) {
            (Some((at, of)), true) => format!("{at} of {of} in {row} {rank} of {len}"),
            (Some((at, of)), false) => format!("{at}/{of} · {rank}/{len}"),
            (None, true) => format!("{row} {rank} of {len}"),
            (None, false) => format!("{rank}/{len}"),
        }
    }
    /// The count in full, as its tooltip says it.
    pub(in crate::app::chat_ui) fn find_count_tip(&self) -> String {
        if self.find_navigation.draft.is_some() {
            return "Messages that contain this text".to_owned();
        }
        let whole = &self.find_navigation.whole;
        let (said, steps) = whole.apart();
        if whole.count().is_none() || said + steps == 0 {
            return "Messages that contain this text".to_owned();
        }
        let counted = |count: usize, one: &str| match count {
            1 => format!("1 {one}"),
            _ => format!("{count} {one}s"),
        };
        let held = match (said, steps) {
            (said, 0) => counted(said, "message"),
            (0, steps) => counted(steps, "step"),
            _ => format!(
                "{} and {}",
                counted(said, "message"),
                counted(steps, "step")
            ),
        };
        let held = if said + steps == 1 {
            format!("{held} contains this text.")
        } else {
            format!("{held} contain this text, newest first.")
        };
        let Some((at, of)) = self.find_here() else {
            return held;
        };
        let of = (of.strip_suffix('+')).map_or_else(|| of.clone(), |of| format!("{of} or more"));
        let row = if whole.current().is_none_or(|hit| hit.said()) {
            "message"
        } else {
            "step"
        };
        format!("Match {at} of {of} in this {row}. {held}")
    }

    /// What is said of the search once it has come to something: the count,
    /// and what it leaves out or why it failed. Nothing of a search that goes
    /// on, which each letter typed starts anew.
    pub(in crate::app::chat_ui) fn find_said(&self) -> Option<String> {
        let mut spoken = self.find_navigation.spoken.borrow_mut();
        if self.find_navigation.draft.is_some() {
            return None;
        }
        let Some(query) = self.find.as_deref().filter(|query| !query.is_empty()) else {
            *spoken = None;
            return None;
        };
        spoken.take_if(|spoken| spoken.query != query);
        let whole = &self.find_navigation.whole;
        if self.find_error().is_some() || (whole.settled() && !whole.awaits_first()) {
            let at = Place {
                item: whole.current().map(|hit| hit.item.clone()),
                here: self.find_here().map(|(at, _)| at),
                found: !whole.is_empty(),
                note: self.find_note().map(|(says, _)| says),
            };
            if let Some(spoken) = spoken.as_mut().filter(|spoken| !spoken.at.left_for(&at)) {
                spoken.at.here = at.here.or(spoken.at.here);
            } else {
                let count = Some(self.find_counted(true)).filter(|count| !count.is_empty());
                let words = match (count, &at.note) {
                    (Some(count), Some(note)) => format!("{count}. {note}"),
                    (Some(count), None) => count,
                    (None, Some(note)) => note.clone(),
                    (None, None) => return None,
                };
                *spoken = Some(Spoken {
                    query: query.to_owned(),
                    at,
                    words,
                });
            }
        }
        spoken.as_ref().map(|spoken| spoken.words.clone())
    }

    /// What the search leaves out, or where a match that is not drawn is, and
    /// what can be done about it.
    pub(in crate::app::chat_ui) fn find_note(
        &self,
    ) -> Option<(String, Option<(&'static str, Action)>)> {
        self.find_note_with(false, false)
    }

    /// [`Self::find_note`], accounting for pane transition and account/workspace
    /// holds so inline recovery buttons stay 1:1 with the stopped card and
    /// dispatch guards.
    pub(in crate::app::chat_ui) fn find_note_with(
        &self,
        transitioning: bool,
        recovery_blocked: bool,
    ) -> Option<(String, Option<(&'static str, Action)>)> {
        if self.find.as_ref().is_none_or(|query| query.is_empty()) {
            return None;
        }
        let target = self.target;
        if let Some(error) = self.find_error() {
            return Some((
                error.to_owned(),
                Some((CommonAction::TryAgain.label(), Action::FindRetry(target))),
            ));
        }
        let whole = &self.find_navigation.whole;
        let again = Some((CommonAction::TryAgain.label(), Action::FindTryAgain(target)));
        if whole.unreached() {
            return Some((
                "This match couldn't be brought into view.".to_owned(),
                again,
            ));
        }
        if let Some(held) = whole.held() {
            let says = match held {
                Held::Next => {
                    "This is the newest match. Reading earlier messages to find the oldest…"
                }
                Held::Previous => "Reading earlier messages to find an older match…",
            };
            return Some((says.to_owned(), None));
        }
        if let Some(hit) = whole.current()
            && let Some(words) = &hit.hidden
        {
            return Some((
                format!("In the part of this output that isn't shown: \"{words}\""),
                self.find_output_copy(&hit.item)
                    .map(|copy| ("Copy output", copy)),
            ));
        }
        let missing = whole.missing(Instant::now()).map(|missing| match missing {
            Missing::Reading => ("Reading earlier messages…".to_owned(), None),
            Missing::Unread(since) => (
                match since.and_then(crate::ui_controls::recorded_ms) {
                    Some(since) => format!(
                        "Messages before {} couldn't be read, so they aren't searched.",
                        crate::ui_controls::Calendar::now().date(since)
                    ),
                    None => {
                        "Earlier messages couldn't be read, so they aren't searched.".to_owned()
                    }
                },
                again.clone(),
            ),
            Missing::NeedsResume => (
                "Older messages load when the chat is resumed. They aren't searched.".to_owned(),
                self.find_recovery_action("Resume chat", transitioning, recovery_blocked),
            ),
            Missing::Older => (
                "Only the loaded part is searched. This chat runs on an older version of cagents."
                    .to_owned(),
                None,
            ),
            Missing::Unconnected => (
                "Only the loaded part is searched until this chat connects.".to_owned(),
                self.find_recovery_action("Connect", transitioning, recovery_blocked),
            ),
            Missing::Gone => (
                "Only the loaded part is searched. Earlier messages are no longer saved."
                    .to_owned(),
                None,
            ),
            Missing::Failed => (
                "Only the loaded part is searched.".to_owned(),
                again.clone(),
            ),
        });
        missing.or_else(|| {
            (whole.settled()
                && whole.apart() == (0, 0)
                && self.selected_subagent.is_none()
                && !self.snapshot.subagents.is_empty())
            .then(|| {
                (
                    "Agents' own chats aren't searched. Open one to search it.".to_owned(),
                    None,
                )
            })
        })
    }

    /// Copies the whole output of `item`, as its row's own Copy does.
    fn find_output_copy(&self, item: &str) -> Option<Action> {
        let item = self.find_item(item)?;
        let row = self.row_target(item);
        Some(match self.excerpted_output_source(item) {
            Some(source) => Action::CopyStep(self.target, row, CopyPart::Output, source),
            None => Action::Copy(self.target, row, CopyPart::Output),
        })
    }

    /// Inline recovery action for Find notes, derived directly from
    /// [`Self::readiness`] so Find never offers a dead button while
    /// transitioning, under account/workspace holds, missing a folder,
    /// `AfterRestart`, unresumable, or `OutOfReach`.
    fn find_recovery_action(
        &self,
        label: &'static str,
        transitioning: bool,
        recovery_blocked: bool,
    ) -> Option<(&'static str, Action)> {
        if recovery_blocked {
            return None;
        }
        let target = self.target;
        match self.readiness(transitioning, self.offers_fresh_conversation()) {
            stopped::Readiness::Recovers(stopped::Press::ResumeSaved) => {
                Some((label, Action::ResumeSaved(target)))
            }
            stopped::Readiness::Recovers(stopped::Press::Reconnect) => {
                Some((label, Action::Reconnect(target)))
            }
            stopped::Readiness::Recovers(stopped::Press::Reopen) => {
                Some((label, Action::ReopenStopped(target.card)))
            }
            stopped::Readiness::Recovers(_)
            | stopped::Readiness::Takes
            | stopped::Readiness::Cannot => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::test_support::{PlacedTexts, laid_out, mounted_chat, operated, said};

    struct FieldBounds {
        id: widget::Id,
        bounds: Option<iced::Rectangle>,
    }

    impl iced::advanced::widget::Operation for FieldBounds {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
        ) {
            operate(self);
        }

        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: iced::Rectangle,
            _: &mut dyn iced::advanced::widget::operation::Focusable,
        ) {
            if id == Some(&self.id) {
                self.bounds = Some(bounds);
            }
        }
    }

    #[test]
    fn roomy_find_bar_omits_empty_gap_anchors_clear_and_pads_count() {
        let items = [
            said("m1", chat::Role::User, "Check refresh token"),
            said(
                "m2",
                chat::Role::Assistant,
                "Single-flight refresh lock handles refresh cleanly.",
            ),
        ];
        let (mut app, target, _handle) = mounted_chat(&items);
        drop(app.open_find(target));
        let renderer = crate::app::tests::headless_renderer();
        let width = 720.0;
        let size = iced::Size::new(width, 80.0);
        let field_id = card_control_id(target.card, "chat-find");

        let measure = |app: &Cagents| {
            let runtime = app.chat_runtime(target).unwrap();
            let mut bar = runtime
                .find_bar(width, false, false)
                .expect("find bar open");
            let (mut tree, node) = laid_out(&mut bar, &renderer, size);
            let field = operated(
                &mut bar,
                &mut tree,
                &node,
                &renderer,
                FieldBounds {
                    id: field_id.clone(),
                    bounds: None,
                },
            )
            .bounds
            .expect("find field bounds");
            let placed = operated(
                &mut bar,
                &mut tree,
                &node,
                &renderer,
                PlacedTexts::default(),
            )
            .0;
            (field, placed)
        };

        // 1. Empty Find bar omits the count cell and fills the bar cleanly.
        let (empty_field, _) = measure(&app);

        // 2. Searching state.
        app.chat_runtime_mut(target).unwrap().find_navigation.draft = Some("ref".into());
        let (searching_field, searching_texts) = measure(&app);
        let searching_bounds = searching_texts
            .iter()
            .find_map(|(t, b)| (t == "Searching…").then_some(*b))
            .expect("Searching… count visible");
        app.chat_runtime_mut(target).unwrap().find_navigation.draft = None;

        // 3. Matched state (e.g. "message 1 of 2" / "1 of 2 in message 1 of 2").
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            "refresh".into(),
        ));
        let (matched_field, matched_texts) = measure(&app);
        let count_text = app.chat_runtime(target).unwrap().find_counted(true);
        assert!(!count_text.is_empty(), "matched search must display count");
        let matched_bounds = matched_texts
            .iter()
            .find_map(|(t, b)| (t == &count_text).then_some(*b))
            .expect("matched count visible");

        // 4. Zero-match state ("No matches").
        drop(find_navigation::find_for_test(
            &mut app,
            target,
            "nonexistent_xyz".into(),
        ));
        let (none_field, none_texts) = measure(&app);
        let none_bounds = none_texts
            .iter()
            .find_map(|(t, b)| (t == "No matches").then_some(*b))
            .expect("No matches count visible");

        // Empty field reclaims the count slot + padding.
        assert!(
            empty_field.width >= matched_field.width + ROOMY_COUNT_FLOOR,
            "empty field ({}) must reclaim the count slot from matched ({})",
            empty_field.width,
            matched_field.width
        );
        // Field width (and thus inline Clear button) stays anchored across
        // Searching…, matched, and No matches.
        assert!(
            (searching_field.width - matched_field.width).abs() < 0.5
                && (matched_field.width - none_field.width).abs() < 0.5,
            "roomy field width must stay anchored across counts: searching={}, matched={}, none={}",
            searching_field.width,
            matched_field.width,
            none_field.width
        );
        // Every non-empty count keeps >= GAP_XS + GAP_S clearance from the
        // input's right border.
        let min_gap = step::GAP_XS + step::GAP_S - 0.5;
        assert!(
            searching_bounds.x - (searching_field.x + searching_field.width) >= min_gap,
            "Searching… too close to input border"
        );
        assert!(
            matched_bounds.x - (matched_field.x + matched_field.width) >= min_gap,
            "matched count too close to input border"
        );
        assert!(
            none_bounds.x - (none_field.x + none_field.width) >= min_gap,
            "No matches too close to input border"
        );
    }

    #[test]
    fn find_note_offers_resume_and_connect_actions() {
        let items = [said("m1", chat::Role::User, "hello world")];
        let (mut app, target, _handle) = mounted_chat(&items);
        drop(app.open_find(target));
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.find = Some("hello".into());

        // Missing::Unconnected -> offers Connect button dispatching Action::Reconnect.
        runtime.connection = Connection::Connecting;
        runtime.disconnected = true;
        runtime.find_navigation.whole.begin();
        let _ = runtime.find_navigation.whole.ask(
            1,
            runtime.snapshot.generation,
            Some(find_navigation::whole::Loaded::Unconnected),
            Instant::now(),
        );
        let (says, offers) = runtime
            .find_note_with(false, false)
            .expect("unconnected search reports a note");
        assert!(says.contains("until this chat connects"), "{says}");
        assert!(
            matches!(offers, Some(("Connect", Action::Reconnect(found))) if found == target),
            "unconnected find note offers Connect: {offers:?}"
        );
        // Transitioning, recovery-blocked, OutOfReach, and AfterRestart omit the button.
        assert!(
            runtime
                .find_note_with(true, false)
                .and_then(|(_, o)| o)
                .is_none(),
            "transitioning must not offer Connect"
        );
        assert!(
            runtime
                .find_note_with(false, true)
                .and_then(|(_, o)| o)
                .is_none(),
            "account/workspace recovery hold must not offer Connect"
        );
        runtime.rejoin = reattach::Rejoin::OutOfReach;
        assert!(
            runtime
                .find_note_with(false, false)
                .and_then(|(_, o)| o)
                .is_none(),
            "OutOfReach must not offer Connect"
        );
        runtime.rejoin = reattach::Rejoin::Left;
        runtime.start_blocked = Some(blocked_recovery::Reopen::AfterRestart);
        assert!(
            runtime
                .find_note_with(false, false)
                .and_then(|(_, o)| o)
                .is_none(),
            "AfterRestart must not offer Connect"
        );
        runtime.start_blocked = None;

        // Missing::NeedsResume on a chat stopped for update -> Action::ReopenStopped.
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.disconnected = false;
        runtime.connection = Connection::Live(_handle.clone());
        runtime.start_blocked = Some(blocked_recovery::Reopen::UpdateStopped);
        runtime.find_navigation.whole.begin();
        let ask = runtime
            .find_navigation
            .whole
            .ask(2, runtime.snapshot.generation, None, Instant::now())
            .expect("whole find asks daemon");
        runtime.find_navigation.whole.answer(
            2,
            2,
            ask,
            Some(Ok(Some(crate::chat::find::Found {
                matches: Vec::new(),
                start: 0,
                end: 0,
                next: crate::chat::find::Place::default(),
                known: None,
                newest: None,
                since: None,
                done: true,
                earlier: crate::chat::find::Earlier::NeedsResume,
                words: false,
            }))),
            Instant::now(),
        );
        let (says, offers) = runtime
            .find_note_with(false, false)
            .expect("needs-resume search reports a note");
        assert!(says.contains("when the chat is resumed"), "{says}");
        assert!(
            matches!(offers, Some(("Resume chat", Action::ReopenStopped(card))) if card == target.card),
            "update-stopped needs-resume find note offers Resume chat via ReopenStopped: {offers:?}"
        );
        runtime.start_blocked = None;

        // Missing::NeedsResume on a connected saved-history reader -> Action::ResumeSaved.
        let mut saved_session = runtime.session.clone();
        saved_session.native_continuity = chat::NativeContinuity::ReconnectOnly;
        saved_session.terminal = None;
        saved_session.launch.session_id = Some("saved-1".into());
        saved_session.proof = Some(crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("find-saved"),
            boot_id: crate::model::BootId::new("find-boot"),
            host_incarnation: crate::model::HostIncarnation::new("find-host"),
        });
        let saved_snapshot = Snapshot {
            exited: true,
            session_id: Some("saved-1".into()),
            native_continuity: chat::NativeContinuity::ReconnectOnly,
            read_only_reason: Some(chat::ReadOnlyReason::NOT_STARTED.into()),
            ..Snapshot::default()
        };
        let saved_handle = Arc::new(ClientHandle::fixture(
            saved_session.clone(),
            saved_snapshot.clone(),
        ));
        runtime.session = saved_session;
        runtime.snapshot = Arc::new(saved_snapshot);
        runtime.connection = Connection::Live(saved_handle);
        assert!(runtime.has_connected_saved_history(&runtime.snapshot));
        let (_, offers) = runtime
            .find_note_with(false, false)
            .expect("saved-history needs-resume search reports a note");
        assert!(
            matches!(offers, Some(("Resume chat", Action::ResumeSaved(found))) if found == target),
            "saved-history needs-resume find note offers Resume chat via ResumeSaved: {offers:?}"
        );
        assert!(
            runtime
                .find_note_with(true, false)
                .and_then(|(_, o)| o)
                .is_none(),
            "transitioning saved-history chat must not offer Resume chat"
        );
        // Missing folder blocks resume via readiness().
        Arc::make_mut(&mut runtime.snapshot).read_only_reason =
            Some(chat::ReadOnlyReason::FolderMissing("/gone".into()).into());
        assert!(
            runtime
                .find_note_with(false, false)
                .and_then(|(_, o)| o)
                .is_none(),
            "missing folder must not offer Resume chat"
        );
    }
}
