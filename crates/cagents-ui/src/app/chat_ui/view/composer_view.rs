use super::*;

/// Minimum width reserved for an attachment transfer caption beside its
/// controls before the controls move beneath it.
const TRANSFER_MIN_LABEL_WIDTH: f32 = 160.0;

fn transfer_row<'a>(
    label: impl Into<Element<'a, Message>>,
    controls: impl IntoIterator<Item = Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::ui_controls::labeled_controls(label, controls)
        .min_label(TRANSFER_MIN_LABEL_WIDTH)
        .spacing(step::GAP_S)
        .label_gap(step::GAP_S)
        .stacked_gap(space::XS)
        .stacked_align(iced::alignment::Horizontal::Left)
        .stack_if_shorter()
        .into()
}

/// Said of a setting that nothing has told of a chat, whose agent isn't there
/// to ask.
const UNHEARD: &str = "Shown after your next message";
/// Said of such a setting while the chat's agent is coming.
const UNHEARD_YET: &str = "Shown once this chat is connected";
/// Said of the account of a chat that nobody tied to it.
const MOVES_WHEN_OUT: &str =
    "If this account runs out, your next message moves to one with usage left.";
const STAYS_WHEN_OUT: &str = "Pinned to this account. The chat stays on it, even when it runs out.";

/// The footer's controls for the conversation's account and agent, each absent
/// where it is hidden or there is nothing to choose.
#[derive(Default)]
pub(super) struct SessionControls<'a> {
    pub(super) account: Option<Element<'a, Message>>,
    pub(super) model: Option<Element<'a, Message>>,
    pub(super) permissions: Option<Element<'a, Message>>,
    pub(super) allow_edits: Option<Element<'a, Message>>,
}

impl Runtime {
    /// The page of history this conversation is waiting on, if any.
    pub(in crate::app::chat_ui) fn paging(&self) -> Option<Page> {
        // What comes before rows kept over a reconnect loads with the place
        // being looked for.
        if self.kept_place.is_some() {
            return self.reaches_history().then_some(Page::Earlier);
        }
        if !self.can_page() {
            return None;
        }
        self.commands
            .iter()
            .find_map(|pending| pending.page)
            .or(self.page_request.map(|(page, _)| page))
            .or(self.snapshot.history_loading.then_some(Page::Earlier))
    }

    /// What the space for history that couldn't be loaded says of it.
    pub(super) fn history_notice(&self, notice: HistoryNotice) -> Element<'static, Message> {
        let button = |label: &'static str, name: &'static str, enabled: bool| {
            widget::button::text(label)
                .id(card_control_id(self.target.card, "retry-history"))
                .name(name)
                .class(crate::app::notice_surface_button())
                .on_press_maybe(enabled.then(|| action(Action::RetryHistory(self.target))))
                .into()
        };
        let (page, cause, retries) = match notice {
            HistoryNotice::Taken { returns } => {
                return crate::app::notice_surface_marked(
                    widget::icon(Icon::Info.handle())
                        .size(crate::app::NOTICE_ICON_SIZE)
                        .into(),
                    crate::app::notice_body("This chat was scrolled in another window."),
                    Some(button(
                        "Show here",
                        "Show these messages in this window",
                        returns,
                    )),
                );
            }
            HistoryNotice::NotKept { gone } => {
                let says = if gone {
                    chat::failure::HISTORY_NOT_SAVED
                } else {
                    "These messages can’t be shown right now."
                };
                return widget::container(
                    design::transcript(says).class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                .center_x(Length::Fill)
                .into();
            }
            HistoryNotice::Failed {
                page,
                cause,
                retries,
            } => (page, cause, retries),
        };
        let retry = button(
            "Retry",
            match page {
                Page::Earlier => "Retry loading earlier messages",
                Page::Newer | Page::Latest => "Retry loading later messages",
            },
            retries,
        );
        crate::app::notice_surface(
            crate::app::NoticeSeverity::Error,
            crate::app::notice_body(match (page, cause) {
                (Page::Earlier, Cause::Lost) => "Earlier messages didn’t arrive.",
                (Page::Earlier, Cause::Refused) => "Earlier messages couldn’t be read.",
                (Page::Newer | Page::Latest, Cause::Lost) => "Later messages didn’t arrive.",
                (Page::Newer | Page::Latest, Cause::Refused) => "Later messages couldn’t be read.",
            }),
            Some(retry),
        )
    }

    /// The submit modes the send controls expose, in the order the keyboard
    /// reaches them: the first is Ctrl+Enter, the second Ctrl+Shift+Enter.
    /// A message just sent is about to start a turn, so what is written
    /// after it steers or waits as it would once the turn shows.
    pub(in crate::app::chat_ui) fn submit_modes(&self) -> &'static [PromptMode] {
        if self.turn_under_way() {
            // A turn being stopped takes nothing steered into it; what is
            // written meanwhile waits for it to stop.
            match self.snapshot.capabilities.steer
                && !self.snapshot.stopping()
                && self.stop_on_return.is_none()
            {
                // The agent takes what is queued too, so one way to send is
                // offered, until a mode chosen for the next turn has it wait.
                true if self.queue_goes_now() => &[PromptMode::Steer],
                // A message taken back from the queue goes back the way it
                // was queued unless the other chord says otherwise.
                true if self.resend == Some(PromptMode::Queue) => {
                    &[PromptMode::Queue, PromptMode::Steer]
                }
                true => &[PromptMode::Steer, PromptMode::Queue],
                false => &[PromptMode::Queue],
            }
        } else {
            &[PromptMode::Send]
        }
    }

    /// Whether a message can be sent as `mode`: one of those offered, or
    /// queued by the keyboard while the agent takes the queue at once.
    pub(in crate::app::chat_ui) fn can_submit(&self, mode: PromptMode) -> bool {
        self.submit_modes().contains(&mode) || mode == PromptMode::Queue && self.queue_goes_now()
    }

    /// Whether the agent takes even what is queued for when it's done: it has
    /// said all it will until the commands it left running end.
    pub(super) fn queue_goes_now(&self) -> bool {
        self.snapshot.waits_on_background_work()
            && self.snapshot.capabilities.steer
            && self.permission_mode_from_next_turn().is_none()
    }

    /// The control that stops the turn.
    ///
    /// A provider whose interrupt does not spare background subagents takes
    /// them down with the turn. Saying so on the control is not enough for
    /// Esc, which is pressed without reading it, so such a cancel waits for a
    /// second press, and [`Self::stop_confirmation`] names what it stops.
    /// The control keeps its size and place while it waits, so the draft
    /// beside it doesn't rewrap and the second press lands where the first
    /// did.
    pub(super) fn stop_control(&self, available: bool) -> Element<'_, Message> {
        let target = self.target;
        let at_stake = self.interrupt_casualties();
        let subagents = if at_stake == 1 {
            "subagent"
        } else {
            "subagents"
        };
        let armed = self.interrupt_armed.is_some() && at_stake > 0;
        // Stop brings the queue back rather than leave it to start by
        // itself. Send now reaches the turn without stopping it, so while
        // it is on offer Stop points there. Some can't come back, such as
        // one too long to edit, and Stop promises nothing of those.
        let returns = self.turn_running() && self.can_take_back_all();
        let spared = if at_stake > 0 {
            "without stopping the turn or its subagents."
        } else {
            "without stopping the turn."
        };
        let others = self.turn_running() && self.waiting_work.outlasts_stop();
        let (queued, messages) = if others {
            ("Your queued messages", "your queued messages")
        } else {
            ("Queued messages", "queued messages")
        };
        let queued = match (returns, self.can_send_now()) {
            (true, true) => Some(format!(
                "{queued} return to the composer. Send now delivers them {spared}"
            )),
            (true, false) => Some(format!("{queued} return to the composer.")),
            (false, true) => Some(format!("Send now delivers {messages} {spared}")),
            (false, false) => None,
        };
        let others = others.then(|| "What others sent stays queued.".to_owned());
        // Stop leaves the turn's background subagents at work where the
        // provider spares them; each has its own Stop.
        let running_on = self
            .snapshot
            .subagents
            .iter()
            .filter(|agent| agent.background && agent.is_live())
            .count();
        let running_on = (at_stake == 0 && running_on > 0 && self.turn_running()).then(|| {
            if running_on == 1 {
                "Its background subagent keeps running.".to_owned()
            } else {
                format!("Its {running_on} background subagents keep running.")
            }
        });
        // A Stop on its way is not asked for twice: the control says it is
        // under way until the provider has taken it.
        let stopping = self.stopping();
        let tooltip = if stopping {
            crate::interaction::RichTip::new("Stopping…")
        } else if armed {
            crate::interaction::RichTip::new(format!(
                "Confirm: stop the turn and its {at_stake} background {subagents}"
            ))
        } else if at_stake > 0 {
            crate::interaction::RichTip::new(format!(
                "Stop the turn and its {at_stake} background {subagents}"
            ))
        } else if self.turn_running() {
            crate::interaction::RichTip::new("Stop the turn")
        } else {
            crate::interaction::RichTip::new("Stop before the turn begins")
                .note("Unsent messages return to the composer.")
        }
        .shortcut("Escape");
        let notes = [running_on, queued, others].into_iter().flatten();
        let tooltip = notes
            .filter(|_| !stopping)
            .fold(tooltip, crate::interaction::RichTip::note);
        // Stop stands where Send does once there is a draft, so it wears the
        // same soft body: a filled square on the composer's lift, not a bare
        // glyph beside the microphone.
        let mut control = crate::ui_controls::icon_button(Icon::Stop, tooltip)
            .soft()
            .id(card_control_id(target.card, "chat-stop"))
            .on_press_maybe((available && !stopping).then(|| action(Action::Interrupt(target))));
        if armed {
            control = control
                .selected(true)
                .tone(crate::design::Tone::Themed(design::destructive_color));
        }
        // Disabled while the stop is on its way, or when the chat cannot be
        // stopped right now, it still says why on hover and to assistive tools.
        if stopping {
            if self.stop_on_return.is_some() && self.disconnected && !self.reconnects_quietly() {
                control = control.disabled_reason("Will stop this turn once reconnected.");
            } else {
                let provider = self.session.launch.provider.label();
                control = control.disabled_reason(format!("{provider} is stopping this turn."));
            }
        } else if !available {
            control = control.disabled_reason(self.stop_disabled_reason());
        }
        control.into()
    }

    /// Why Stop cannot be pressed right now when no stop is already on its way.
    pub(super) fn stop_disabled_reason(&self) -> Cow<'static, str> {
        if self.closed_elsewhere {
            "This chat was closed in another window.".into()
        } else if self.queued.is_some() {
            "Your first message is still being sent.".into()
        } else if self.provider_stopped() {
            format!("{} isn't running.", self.session.launch.provider.label()).into()
        } else if self.disconnected && !self.reconnects_quietly() {
            "Stop is available once this chat is reached again.".into()
        } else {
            "This chat isn't ready to stop right now.".into()
        }
    }

    /// Whether the composer is empty, nothing is on its way into it and no
    /// file waits there for its device, so a message written for the reader
    /// would displace nothing of theirs and take nothing along.
    pub(in crate::app::chat_ui) fn composer_is_untouched(&self) -> bool {
        !self.composer_has_draft()
            && self.attachment_inserts.count() == 0
            && !self.attachment_inserts.owes_device()
            && !self.choosing_attachments()
    }

    /// Whether the composer holds something to send: words or attachments.
    pub(in crate::app::chat_ui) fn composer_has_draft(&self) -> bool {
        !self.attachments.is_empty()
            || !self.composer.quotes().is_empty()
            || self
                .composer
                .lines()
                .any(|line| !line.text.trim().is_empty())
    }

    /// While a cancel that also stops background subagents waits for its
    /// second press, what that press stops.
    pub(super) fn stop_confirmation(&self) -> Option<Element<'_, Message>> {
        let at_stake = self.interrupt_casualties();
        (self.interrupt_armed.is_some() && at_stake > 0).then(|| {
            // A draft takes Stop's place, leaving Escape the only way to
            // confirm; naming a button that isn't there sends the reader
            // looking for it.
            let again = if self.composer_has_draft() {
                "Esc"
            } else {
                "Stop or Esc"
            };
            let subagents = if at_stake == 1 {
                "subagent"
            } else {
                "subagents"
            };
            widget::container(
                widget::text(format!(
                    "Press {again} again to stop the turn and its {at_stake} background {subagents}"
                ))
                .size(design::text_caption())
                .live(Live::Polite)
                .class(cosmic::theme::Text::Custom(design::destructive_text)),
            )
            .padding(iced::Padding::from([space::XS, COMPOSER_PADDING]))
            .into()
        })
    }

    /// Beside a plan that waits, says that what the composer already held
    /// goes as a message, with the way to ask for changes with it instead.
    pub(super) fn message_beside_plan_view(&self, read_only: bool) -> Option<Element<'_, Message>> {
        (!read_only && self.message_beside_plan()).then(|| {
            widget::container(
                widget::row::with_children(vec![
                    design::caption("This will be sent as a message, not as changes to the plan.")
                        .live(Live::Polite)
                        .into(),
                    widget::button::link("Ask for changes with it")
                        .on_press(action(Action::AskForChangesWithDraft(self.target)))
                        .into(),
                ])
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .wrap(),
            )
            .padding(iced::Padding::from([space::XS, COMPOSER_PADDING]))
            .into()
        })
    }

    /// How many times the draft's text names `attachment`, an image whose
    /// chip then stands there, or `None` for one the tray shows instead: a
    /// file, an image without a reference of cagents' own, or any image
    /// while the draft's references are not counted, so that none goes
    /// unshown.
    pub(in crate::app::chat_ui) fn inline_occurrences(
        &self,
        attachment: &Attachment,
    ) -> Option<usize> {
        let reference = attachment.reference.as_ref()?;
        let count = self.reference_counts.as_ref()?.count(reference.number);
        (count > 0).then_some(count)
    }

    /// The draft's images as chips at their references in the text,
    /// numbered from 1 in the order the text first names each. The keyboard
    /// and assistive tools take them grouped by image in that order, every
    /// chip of one image before the next image's, rather than strictly by
    /// position when an image is named twice. The number is the message's
    /// own; the reference, and the image it names, are unchanged.
    pub(in crate::app::chat_ui) fn inline_chips(
        &self,
        target: Target,
        fixed: bool,
    ) -> Vec<crate::ui_controls::field::InlineChip<'_, Message>> {
        let (undo, redo) = if fixed {
            (None, None)
        } else {
            (
                self.composer_history(target, false),
                self.composer_history(target, true),
            )
        };
        let mut chips = Vec::new();
        let Some(counts) = &self.reference_counts else {
            return chips;
        };
        let named = counts.order().iter().filter_map(|named| {
            self.attachments.iter().enumerate().find(|(_, attachment)| {
                attachment
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.number == *named)
            })
        });
        for ((index, attachment), number) in named.zip(1..) {
            let Some(occurrences) = self.inline_occurrences(attachment) else {
                continue;
            };
            let Some(reference) = &attachment.reference else {
                continue;
            };
            let token = reference.token();
            let source =
                attachment_source(attachment).filter(|source| *source != reference.label());
            let name = match source {
                Some(source) => format!("Image {number}, {source}"),
                None => format!("Image {number}"),
            };
            let width = inline_chip_width(number, !fixed);
            let marked = self.caret_reference == Some(reference.id);
            // As in the tray, Delete on a focused chip keeps the keyboard on
            // the images, while its × hands it back to the message.
            let removal =
                |how| (!fixed).then(|| action(Action::RemoveAttachment(target, index, how)));
            for occurrence in 0..occurrences {
                let tile = attachment_tile::tile(
                    inline_chip_id(target.card, reference.number, occurrence),
                    inline_chip_face(self.thumbnails.handle(&attachment.path), number, !fixed),
                    inline_chip_close(removal(Removal::Pointer)),
                    name.clone(),
                    removal(Removal::Key),
                )
                .inline()
                .marked(marked)
                .on_open((!fixed).then(|| action(Action::OpenAttachment(target, index))))
                .on_history(undo.clone(), redo.clone());
                // Only a chip that opens its image says so.
                let element = if fixed {
                    tile.into()
                } else {
                    crate::interaction::tooltip_above(tile, "Preview")
                };
                chips.push(crate::ui_controls::field::InlineChip {
                    token: token.clone(),
                    label: Some(format!("Image {number}")),
                    width,
                    element,
                });
            }
        }
        chips
    }

    /// The attachments the text does not name, as one compact strip above
    /// the message: a tile per image without a reference, with its
    /// thumbnail, and per file, wrapping onto more rows in a narrow pane
    /// rather than hiding any off its edge.
    pub(super) fn attachment_tray(
        &self,
        target: Target,
        fixed: bool,
    ) -> Option<Element<'_, Message>> {
        let tiles: Vec<_> = self
            .composer
            .quotes()
            .iter()
            .enumerate()
            .map(|(index, quote)| self.quote_tile(target, index, quote, fixed))
            .chain(
                self.attachments
                    .iter()
                    .enumerate()
                    .filter(|(_, attachment)| {
                        self.inline_occurrences(attachment).is_none()
                            && !(self.pictures_above && is_image_attachment(attachment))
                    })
                    .map(|(index, attachment)| {
                        self.attachment_tile(target, index, attachment, fixed)
                    }),
            )
            .collect();
        if tiles.is_empty() {
            return None;
        }
        let tiles = widget::row::with_children(tiles)
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .wrap()
            .vertical_spacing(step::GAP_S)
            .into();
        let lines = self.composer.open_quote().map(|(index, quote)| {
            let id = card_control_id(target.card, &format!("chat-quote-lines-{index}"));
            quoted_lines(id, target, quote, None)
        });
        Some(
            widget::column::with_children(std::iter::once(tiles).chain(lines).collect::<Vec<_>>())
                .spacing(step::GAP_S)
                .padding([step::GAP_XS, step::GAP_M])
                .into(),
        )
    }

    /// The most rows of pictures shown at once above the message in a box
    /// `height` tall, past which they scroll.
    fn picture_rows(height: f32) -> f32 {
        if height < BOX_WITH_TWO_PICTURE_ROWS {
            1.0
        } else {
            2.0
        }
    }

    /// The tallest the text grows in the new-chat box, `height` tall at most,
    /// so that the box keeps its pictures and controls inside the window.
    pub(super) fn boxed_text_ceiling(&self, height: f32) -> f32 {
        let pictures = if self.shows_pictures() {
            Self::picture_rows(height) * (PICTURE_HEIGHT + step::GAP_S)
        } else {
            0.0
        };
        (height - BOX_CONTROLS - pictures).max(composer_line_height() + 2.0 * composer_inset_y())
    }

    fn shows_pictures(&self) -> bool {
        self.pictures_above
            && (self.attachment_inserts.image_saves() != 0
                || self.attachments.iter().any(is_image_attachment))
    }

    /// Whether all that is loading has its place among the pictures, so no
    /// caption says it too.
    pub(super) fn loads_pictures_only(&self) -> bool {
        self.pictures_above
            && self.attachment_inserts.image_saves() == self.attachment_inserts.count()
            && self.attachment_inserts.transfers.percent().is_none()
    }

    /// Where the composer says how its loading attachments are getting on,
    /// with a way to stop sending them to a device; and, once a device didn't
    /// receive some, why, with a way to send them again or let them go. One
    /// can fail while others are still on their way.
    pub(super) fn attachment_transfer_row(&self, target: Target) -> Option<Element<'_, Message>> {
        let rows: Vec<_> = self
            .attachment_loading_row(target)
            .into_iter()
            .chain(self.unsent_attachments_row(target))
            .collect();
        (!rows.is_empty()).then(|| {
            widget::column::with_children(rows)
                .spacing(step::GAP_XS)
                .into()
        })
    }

    fn attachment_loading_row(&self, target: Target) -> Option<Element<'_, Message>> {
        let caption = self.attachment_loading_caption()?;
        if self.loads_pictures_only() {
            return None;
        }
        // Its percentage changes too often to be read out each time.
        let caption = design::caption(caption)
            .class(cosmic::theme::Text::Custom(design::muted_text))
            .wrapping(iced::widget::text::Wrapping::Word);
        // What is saved here is done before a button could be pressed.
        if self.attachment_inserts.transfers.percent().is_none() {
            return Some(caption.into());
        }
        Some(transfer_row(
            caption.width(Length::Fill),
            [crate::ui_controls::button::quiet("Cancel")
                .compact()
                .on_press(action(Action::CancelAttachmentTransfers(target)))
                .into()],
        ))
    }

    fn unsent_attachments_row(&self, target: Target) -> Option<Element<'_, Message>> {
        let unsent = self.attachment_inserts.unsent.as_ref()?;
        // Sending them again sends the message that waited for them too.
        let again = if unsent.send.is_some() {
            "Send again"
        } else {
            "Retry"
        };
        let label = widget::row::with_children(vec![
            crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE),
            design::caption(unsent.caption())
                .live(Live::Polite)
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
        ])
        .spacing(step::GAP_S)
        .align_y(Alignment::Center);
        Some(transfer_row(
            label,
            [
                crate::ui_controls::button::secondary(again)
                    .compact()
                    .on_press(action(Action::RetryUnsentAttachments(target)))
                    .into(),
                crate::ui_controls::button::quiet("Discard")
                    .compact()
                    .on_press(action(Action::DiscardUnsentAttachments(target)))
                    .into(),
            ],
        ))
    }

    /// The draft's images side by side, large enough to be recognized before
    /// they are sent, with room for those still being read. Those that don't
    /// fit beside each other wrap, and scroll once they are many.
    pub(super) fn pictures_above(
        &self,
        target: Target,
        fixed: bool,
        height: f32,
    ) -> Option<Element<'_, Message>> {
        if !self.shows_pictures() {
            return None;
        }
        let history = |redo| {
            (!fixed)
                .then(|| self.composer_history(target, redo))
                .flatten()
        };
        let pictures = self
            .attachments
            .iter()
            .enumerate()
            .filter(|(_, attachment)| is_image_attachment(attachment))
            .zip(1..)
            .map(|((index, attachment), number)| {
                let removal =
                    |how| (!fixed).then(|| action(Action::RemoveAttachment(target, index, how)));
                let label = format!("Image {number}");
                let name = match attachment_source(attachment)
                    .filter(|source| *source != attachment_title(attachment))
                {
                    Some(source) => format!("{label}, {source}"),
                    None => label,
                };
                attachment_tile::tile(
                    attachment_tile_id(target.card, index),
                    picture_face(self.thumbnails.handle(&attachment.path)),
                    attachment_close(removal(Removal::Pointer)),
                    name,
                    removal(Removal::Key),
                )
                .close_shown()
                .on_open((!fixed).then(|| action(Action::OpenAttachment(target, index))))
                .on_history(history(false), history(true))
                .into()
            });
        let loading = (0..self.attachment_inserts.image_saves()).map(|_| picture_face(None));
        let row = widget::row::with_children(pictures.chain(loading).collect::<Vec<_>>())
            .spacing(step::GAP_S)
            .wrap()
            .vertical_spacing(step::GAP_S);
        // Room for a focused picture's ring, which stands outside it.
        const RING_ROOM: f32 = 2.0;
        let row = widget::container(row).padding(design::with_vertical_rail([RING_ROOM; 2].into()));
        let rows = Self::picture_rows(height);
        Some(
            widget::container(crate::interaction::overflow_fade_y(
                widget::scrollable(row)
                    .id(pictures_id(target.card))
                    // The newest comes last, and is the one to recognize.
                    .anchor_bottom()
                    .height(Length::Shrink),
                design::raised,
            ))
            .max_height(
                step::GAP_XS + rows * PICTURE_HEIGHT + (rows - 1.0) * step::GAP_S + 2.0 * RING_ROOM,
            )
            .padding(iced::Padding::from([0.0, step::GAP_M]).top(step::GAP_XS))
            .into(),
        )
    }

    /// Quoted lines as the draft holds them: the attachments' tile, which
    /// shows the lines when it is opened.
    fn quote_tile<'a>(
        &'a self,
        target: Target,
        index: usize,
        quote: &'a quotes::Quote,
        fixed: bool,
    ) -> Element<'a, Message> {
        let history = |redo| {
            (!fixed)
                .then(|| self.composer_history(target, redo))
                .flatten()
        };
        let removal =
            |removal| (!fixed).then(|| action(Action::RemoveQuote(target, index, removal)));
        let open = self
            .composer
            .open_quote()
            .is_some_and(|(shown, _)| shown == index);
        let trailing = if fixed {
            step::GAP_S
        } else {
            ATTACHMENT_CLOSE + 6.0
        };
        let tile = attachment_tile::tile(
            quote_tile_id(target.card, index),
            quote_chip_face(quote, open, trailing).class(design::surface(
                Some(design::sunken),
                [design::RADIUS_S; 4],
                true,
            )),
            widget::container(attachment_close(removal(Removal::Pointer)))
                .center_y(Length::Fixed(ATTACHMENT_CHIP - 6.0)),
            quote.name(),
            removal(Removal::Key),
        )
        .on_open(Some(action(Action::ToggleQuote(target, index))))
        .on_history(history(false), history(true));
        crate::interaction::tooltip_above(tile, quote_tip(open))
    }

    /// The message's undo, or redo with `redo`, when its history has a step
    /// that way; a chord with none is left to the workspace.
    pub(super) fn composer_history(&self, target: Target, redo: bool) -> Option<Message> {
        let step = if redo {
            self.composer_undo.can_redo()
        } else {
            self.composer_undo.can_undo()
        };
        step.then(|| action(Action::ComposerUndo(target, redo)))
    }

    pub(super) fn attachment_tile<'a>(
        &'a self,
        target: Target,
        index: usize,
        attachment: &'a Attachment,
        fixed: bool,
    ) -> Element<'a, Message> {
        let label = attachment_title(attachment);
        // While the draft is fixed, so are its attachments, for the keyboard
        // as for the ×, and the message's history.
        let (undo, redo) = if fixed {
            (None, None)
        } else {
            (
                self.composer_history(target, false),
                self.composer_history(target, true),
            )
        };
        let removal =
            |removal| (!fixed).then(|| action(Action::RemoveAttachment(target, index, removal)));
        let remove = removal(Removal::Key);
        let close = widget::container(attachment_close(removal(Removal::Pointer)))
            .center_y(Length::Fixed(ATTACHMENT_CHIP - 6.0));
        let id = attachment_tile_id(target.card, index);
        // Room at the trailing end for the × it reveals, where it has one.
        let trailing = if fixed {
            step::GAP_S
        } else {
            ATTACHMENT_CLOSE + 6.0
        };
        if !is_image_attachment(attachment) {
            let face = file_chip(&label, trailing);
            // The chip names the file; where it is, the path, waits for the
            // pointer, above the chip rather than over the draft below it.
            return crate::interaction::tooltip_above(
                attachment_tile::tile(id, face, close, label, remove).on_history(undo, redo),
                attachment.path.display().to_string(),
            );
        }
        let source = attachment_source(attachment).filter(|source| *source != label);
        let name = match source {
            Some(source) => format!("{label}, {source}"),
            None => label.clone(),
        };
        let marked = attachment
            .reference
            .as_ref()
            .is_some_and(|reference| self.caret_reference == Some(reference.id));
        // Everything a reader needs is on the chip itself, so it has no
        // tooltip of its own to cover it or its neighbours, unless the file
        // it came from is named too long to show whole.
        let full = source
            .filter(|source| source.chars().count() > ATTACHMENT_NAME_LIMIT)
            .map(str::to_owned);
        let tile = attachment_tile::tile(
            id,
            image_chip(
                self.thumbnails.handle(&attachment.path),
                label,
                source,
                trailing,
            ),
            close,
            name,
            remove,
        )
        .on_open((!fixed).then(|| action(Action::OpenAttachment(target, index))))
        .on_history(undo, redo)
        .marked(marked);
        match full {
            Some(full) => crate::interaction::tooltip_above(tile, full),
            None => tile.into(),
        }
    }

    /// The `+` at the composer's leading edge, and the menu it opens while it
    /// is open.
    ///
    /// Attaching, steering timing and the conversation commands are each used
    /// now and then, so they share one entry point instead of each holding a
    /// toolbar slot beside the draft. `None` when the conversation offers none
    /// of them.
    pub(super) fn composer_actions(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> Option<(Element<'_, Message>, Option<Element<'_, Message>>)> {
        let target = self.target;
        let snapshot = &self.snapshot;
        let rows = self.composer_action_rows(transitioning, waiting_for_workspace);
        if rows.is_empty() && !self.composer_menu_searchable() {
            return None;
        }
        let open = self.composer_actions || self.branch_picker;
        let label = if rows.iter().any(|(row, _)| *row == ComposerRow::Attach) {
            "Attach files and more actions"
        } else {
            "More actions"
        };
        let anchor = crate::ui_controls::icon_button(Icon::Plus, label)
            .id(card_control_id(target.card, "chat-actions"))
            .selected(open)
            .on_press(action(Action::ComposerActions(target, !open)));
        let popup = open.then(|| {
            let content: Element<'_, Message> =
                if self.branch_picker {
                    // Until the fork points are listed, the ones shown are the
                    // last listing's, and nothing forks while that is asked.
                    let enabled = self.can_fork(transitioning, waiting_for_workspace);
                    let part = |lines| {
                        crate::ui_controls::popover_part(
                            widget::column::with_children(lines).spacing(step::GAP_S),
                            PICKER_INSET,
                        )
                    };
                    let mut parts: Vec<Element<'_, Message>> = Vec::new();
                    let mut choices: Vec<Element<'_, Message>> = Vec::new();
                    let codex = self.session.launch.provider == Provider::Codex;
                    choices
                        .push(crate::ui_controls::among_rows(design::heading("Fork chat")).into());
                    if waiting_for_workspace {
                        choices.push(
                            crate::ui_controls::among_rows(design::caption(WAITING_FOR_WORKSPACE))
                                .into(),
                        );
                    }
                    choices.push(
                        crate::ui_controls::among_rows(design::caption(if codex {
                            "Start a new chat after a completed turn, or copy the whole chat."
                        } else {
                            "Start a new chat before a prompt, then edit or resend its draft."
                        }))
                        .into(),
                    );
                    let mut fork_rows: Vec<Element<'_, Message>> =
                        Vec::with_capacity(snapshot.branch_points.len() + usize::from(codex));
                    if codex {
                        fork_rows.push(crate::ui_controls::listbox::option(
                            menu_row(
                                Some(Icon::Branch),
                                "Fork entire chat",
                                "",
                                crate::ui_controls::FadeEdge::End,
                                None,
                                RowCurrent::Menu,
                            )
                            .name("Fork entire chat")
                            .on_press_maybe(enabled.then(|| {
                                action(Action::Command(target, Command::Branch { id: None }))
                            })),
                            false,
                        ));
                    }
                    for point in &snapshot.branch_points {
                        let row: Element<'_, Message> = menu_row(
                            None,
                            point.label.as_str(),
                            "",
                            crate::ui_controls::FadeEdge::End,
                            None,
                            RowCurrent::Menu,
                        )
                        .name(point.label.as_str())
                        .on_press_maybe(enabled.then(|| {
                            action(Action::Command(
                                target,
                                Command::Branch {
                                    id: Some(point.id.clone()),
                                },
                            ))
                        }))
                        .into();
                        fork_rows.push(crate::ui_controls::listbox::option(
                            crate::interaction::tooltip(row, point.label.as_str()),
                            false,
                        ));
                    }
                    let mut at_messages = false;
                    for (label, item) in self.forks_at_messages() {
                        at_messages = true;
                        let row: Element<'_, Message> =
                            menu_row(
                                None,
                                label.clone(),
                                "",
                                crate::ui_controls::FadeEdge::End,
                                None,
                                RowCurrent::Menu,
                            )
                            .name(label.clone())
                            .on_press_maybe(enabled.then(|| {
                                action(Action::EditInNewChat(target, self.row_target(item)))
                            }))
                            .into();
                        fork_rows.push(crate::ui_controls::listbox::option(
                            crate::interaction::tooltip(row, label),
                            false,
                        ));
                    }
                    if !fork_rows.is_empty() {
                        parts.push(part(std::mem::take(&mut choices)));
                        parts.push(crate::ui_controls::popover_list(
                            crate::ui_controls::listbox::listbox(
                                crate::ui_controls::pointer_moves_focus(
                                    widget::column::with_children(fork_rows),
                                ),
                                card_option_id(target.card, "chat-fork-options"),
                                "Fork points",
                            ),
                            card_control_id(target.card, "chat-fork-rows"),
                            COMPOSER_MENU_CEILING,
                            PICKER_INSET,
                        ));
                    }
                    if at_messages && snapshot.has_earlier {
                        choices.push(
                            crate::ui_controls::among_rows(design::caption(
                                "Scroll up in the chat to load earlier prompts to fork from.",
                            ))
                            .into(),
                        );
                    }
                    if snapshot.capabilities.branch
                        && snapshot.branch_points.is_empty()
                        && self.goes_by_returning()
                    {
                        // Only the agent can list them, and opening this starts
                        // none.
                        let provider = self.session.launch.provider.label();
                        let listing = matches!(
                            &self.idle_resume,
                            Some((_, IdleResumeAction::Command(Command::ListBranches)))
                        );
                        choices.push(
                            crate::ui_controls::among_rows(design::caption(format!(
                                "Showing where to fork starts {provider} again, as a message would."
                            )))
                            .into(),
                        );
                        choices.push(
                            crate::ui_controls::button::secondary("Show where to fork")
                                .instead("Loading…", listing)
                                .id(card_control_id(target.card, "chat-fork-list"))
                                .width(Length::Fill)
                                .on_press_maybe((enabled && !listing).then(|| {
                                    action(Action::Command(target, Command::ListBranches))
                                }))
                                .into(),
                        );
                    }
                    choices.push(
                        crate::ui_controls::button::secondary("Back")
                            .id(card_control_id(target.card, FORK_BACK_CONTROL))
                            .on_press(action(Action::BranchPicker(target, false)))
                            .into(),
                    );
                    parts.push(part(choices));
                    widget::column::with_children(parts)
                        .spacing(step::GAP_S)
                        .into()
                } else {
                    self.composer_menu_view(transitioning, waiting_for_workspace)
                };
            widget::container(crate::ui_controls::popover_parts(
                content,
                COMPOSER_MENU_WIDTH,
                PICKER_INSET,
            ))
            .id(card_control_id(target.card, COMPOSER_MENU))
            .into()
        });
        Some((anchor.into(), popup))
    }

    /// Whether `row` in the `+` menu sits beneath the hairline divider between
    /// Actions and Commands/Skills.
    pub(in crate::app::chat_ui) fn composer_menu_row_after_divider(
        &self,
        row: usize,
        transitioning: bool,
        waiting: bool,
    ) -> bool {
        let entries = self.composer_menu(transitioning, waiting);
        let has_actions = entries
            .iter()
            .any(|(entry, _)| matches!(entry, MenuEntry::Row(_)));
        has_actions
            && entries
                .get(row)
                .is_some_and(|(entry, _)| matches!(entry, MenuEntry::Named(_)))
    }

    /// The `+` menu's own list: a search when there are commands or skills
    /// to find, then the composer's actions, then the commands and skills
    /// the search matches.
    pub(super) fn composer_menu_view(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> Element<'_, Message> {
        let target = self.target;
        let snapshot = &self.snapshot;
        let entries = self.composer_menu(transitioning, waiting_for_workspace);
        let controls = self.composer_menu_controls(&entries);
        // Enter in the search takes the row it marks, which Up and Down move,
        // so while the search has the keyboard that row is filled and shows
        // the key. Once the keyboard moves into the rows, the row it is on is
        // filled and Enter takes that one instead; without a search it opens
        // there.
        let searchable = self.composer_menu_searchable();
        let chosen = (searchable && self.composer_search_focused)
            .then(|| self.composer_menu_choice(&entries, &controls))
            .flatten();
        let marked = chosen.map(|index| controls[index].clone());
        let mut rows: Vec<Element<'_, Message>> = Vec::with_capacity(entries.len() + 1);
        let mut saw_action = false;
        let mut divided = false;
        for (index, ((entry, enabled), control)) in entries.into_iter().zip(controls).enumerate() {
            let is_named = matches!(entry, MenuEntry::Named(_));
            if is_named && saw_action && !divided {
                rows.push(
                    widget::container(step::hairline_divider())
                        .padding(iced::Padding::from([space::XS, design::list::INSET]))
                        .width(Length::Fill)
                        .into(),
                );
                divided = true;
            }
            let current = chosen.map_or(RowCurrent::Menu, |chosen| RowCurrent::Searched {
                enter: chosen == index,
            });
            // The pointer moves the row Enter takes, as the arrows do.
            let marks = (enabled && chosen.is_some_and(|chosen| chosen != index))
                .then(|| action(Action::ComposerActionsPoint(target, control.clone())));
            let row_element: Element<'_, Message> = match entry {
                MenuEntry::Row(row) => {
                    saw_action = true;
                    let pressed = enabled.then(|| action(self.composer_row_action(row)));
                    let (icon, label, description, name): (_, Cow<'_, str>, Cow<'_, str>, _) =
                        match row {
                            ComposerRow::Attach => (
                                Icon::Attachment,
                                "Attach files or images".into(),
                                "Add to this draft".into(),
                                None,
                            ),
                            ComposerRow::Plan => {
                                let back = self.plan_toggle().unwrap_or(PLAN_MODE);
                                if back == PLAN_MODE {
                                    (
                                        Icon::List,
                                        "Plan mode".into(),
                                        "Explore and plan before making changes".into(),
                                        None,
                                    )
                                } else {
                                    (
                                        Icon::List,
                                        "Leave plan mode".into(),
                                        format!(
                                            "Return to {}",
                                            chat::permission_mode::label(
                                                self.session.launch.provider,
                                                back,
                                            )
                                        )
                                        .into(),
                                        None,
                                    )
                                }
                            }
                            ComposerRow::Steering => {
                                let wait = snapshot.interrupt_mode.as_deref() == Some("wait");
                                if wait {
                                    (
                                        Icon::Jump,
                                        "Read at next step".into(),
                                        "Now waits until turn ends".into(),
                                        Some(
                                            "Read at next step. Now waits until the turn ends; press to read messages at its next step",
                                        ),
                                    )
                                } else {
                                    (
                                        Icon::Jump,
                                        "Wait until turn ends".into(),
                                        "Now reads at next step".into(),
                                        Some(
                                            "Wait until turn ends. Now reads messages at its next step; press to wait until it finishes",
                                        ),
                                    )
                                }
                            }
                            ComposerRow::Fork => (
                                Icon::Branch,
                                "Fork chat".into(),
                                "Branch from an earlier turn".into(),
                                None,
                            ),
                            ComposerRow::Compact => (
                                Icon::Compress,
                                "Compact chat".into(),
                                "Summarize earlier turns".into(),
                                Some("Compact the chat: summarize earlier turns to free context"),
                            ),
                        };
                    let mut button = menu_row(
                        Some(icon),
                        label.clone(),
                        description,
                        crate::ui_controls::FadeEdge::End,
                        None,
                        current,
                    )
                    .id(control)
                    .on_press_maybe(pressed);
                    button = button.name(name.map_or(label, Cow::Borrowed));
                    Element::from(button)
                }
                MenuEntry::Named(name) => {
                    let insertion = name.insertion.clone().into_owned();
                    let kind = completion_kind(name.kind);
                    // Leading `/` already tells a reader a row is a command;
                    // only skills carry a quiet tag so command descriptions
                    // keep the room they need.
                    let badge = (name.kind == completion::Kind::Skill).then_some(kind);
                    menu_row(
                        None,
                        name.label(),
                        name.description,
                        crate::ui_controls::FadeEdge::End,
                        badge,
                        current,
                    )
                    .name(format!("{kind}: {}", name.label()))
                    .id(control)
                    .on_press_maybe(
                        enabled.then(|| action(Action::ComposerName(target, insertion))),
                    )
                    .into()
                }
            };
            rows.push(crate::ui_controls::listbox::option(
                crate::ui_controls::pointed(row_element, marks),
                chosen == Some(index),
            ));
        }
        let empty = rows.is_empty();
        // The rows scroll beneath the search field inside the popover.
        let list = crate::ui_controls::popover_list(
            crate::ui_controls::listbox::listbox(
                crate::ui_controls::pointer_moves_focus(widget::column::with_children(rows)),
                card_option_id(target.card, COMPOSER_OPTIONS),
                "Actions, commands and skills",
            ),
            card_control_id(target.card, COMPOSER_ROWS),
            COMPOSER_MENU_CEILING,
            PICKER_INSET,
        );
        let mut content: Vec<Element<'_, Message>> = Vec::new();
        if searchable {
            let search = crate::ui_controls::field::search(
                "Search actions, commands and skills",
                self.composer_actions_query.as_str(),
            )
            .id(card_control_id(target.card, COMPOSER_SEARCH))
            .width(Length::Fill)
            .on_input(move |query| action(Action::ComposerActionsQuery(target, query)))
            .on_focus(action(Action::ComposerSearchFocus(target, true)))
            .on_unfocus(action(Action::ComposerSearchFocus(target, false)))
            // The keyboard stays here while the arrows move the mark, so
            // the search names the marked row to a screen reader.
            .combobox(card_option_id(target.card, COMPOSER_OPTIONS), marked)
            .on_submit(move |_| action(Action::ComposerActionsSubmit(target)));
            let search = crate::interaction::focused_key(search, move |event| {
                let keyboard::Event::KeyPressed { key, modifiers, .. } = event else {
                    return None;
                };
                match MenuKey::of(key, *modifiers)? {
                    MenuKey::Down => Some(action(Action::ComposerActionsStep(target, false))),
                    MenuKey::Up => Some(action(Action::ComposerActionsStep(target, true))),
                    _ => None,
                }
            });
            content.push(crate::ui_controls::popover_part(search, PICKER_INSET));
        }
        if empty {
            content.push(crate::ui_controls::popover_part(
                widget::container(
                    design::caption("Nothing matches")
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                // On the search field's text column.
                .padding([space::XS, design::list::label_offset()]),
                PICKER_INSET,
            ));
        } else {
            content.push(list);
        }
        widget::column::with_children(content)
            .spacing(space::XS)
            .into()
    }

    /// The account, model, reasoning effort, and permission mode, at the
    /// status line's own scale.
    ///
    /// They come back in two groups: the account leading the row, and the
    /// model followed by its permission mode at the footer's trailing edge.
    ///
    /// These were three full-size dropdowns stacked above the composer, which
    /// gave settings a reader changes occasionally more room than the message
    /// they were about to send. While a session is switching they are drawn as
    /// plain text: the values still matter, and a row of disabled controls
    /// says nothing a reader can act on.
    pub(super) fn session_controls<'a>(
        &'a self,
        transitioning: bool,
        accounts: Option<ChatAccounts<'a>>,
        offers: Vec<Offer<'a>>,
        default_footer: Option<DefaultFooter>,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
        status_bar: crate::settings::ComposerStatusBar,
    ) -> SessionControls<'a> {
        let target = self.target;
        let snapshot = &self.snapshot;
        let mut controls = SessionControls::default();
        if (status_bar.account || self.account_picker)
            && let Some(accounts) = accounts
        {
            controls.account = Some(self.account_picker(accounts, transitioning, shortcuts, fit));
        }
        let draft = self.is_draft();
        let listed = snapshot.capabilities.model_selection && !snapshot.models.is_empty();
        if (status_bar.model || self.model_picker.is_some())
            && (listed || draft || self.settings_unheard())
        {
            let own = offers
                .iter()
                .find(|offer| offer.provider == self.session.launch.provider);
            let default_effort = own
                .and_then(|offer| offer.catalog)
                .and_then(|catalog| catalog.default_effort(self.shown_model().id));
            let unheard = self.model_unheard();
            let label = if unheard {
                Cow::Borrowed("Model")
            } else {
                footer_model_label(
                    snapshot,
                    self.shown_model(),
                    draft,
                    self.session.launch.provider,
                    fit,
                    own.and_then(|offer| advertised_default(offer.models, offer.catalog)),
                    default_effort,
                )
            };
            controls.model = Some(if unheard && (transitioning || !listed) {
                crate::interaction::tooltip_above(
                    footer_cell(crate::ui_controls::FadeText::caption(label)),
                    if transitioning { UNHEARD_YET } else { UNHEARD },
                )
            } else if transitioning || !(listed || draft) {
                // Named as the picker names it, so it doesn't change for the
                // moment this takes.
                if fit == FooterFit::Tight {
                    let tip = format!("Model: {label}");
                    crate::interaction::tooltip_above(
                        footer_cell(
                            crate::ui_controls::FadeText::caption(without_default(label))
                                .limit(fit.label_limit())
                                .least(FOOTER_NAME_LEAST),
                        ),
                        tip,
                    )
                } else {
                    let cell = footer_cell(
                        crate::ui_controls::FadeText::caption(label.clone())
                            .limit(fit.label_limit()),
                    );
                    bounded(cell, &label, "Model", fit.label_limit())
                }
            } else {
                self.model_picker(label, offers, default_footer, shortcuts, fit)
            });
        }
        if (status_bar.permissions || self.permission_picker)
            && !snapshot.capabilities.permission_modes.is_empty()
        {
            let modes = &snapshot.capabilities.permission_modes;
            let chosen = self.chosen_permission_mode();
            let provider = self.session.launch.provider;
            let must_choose = self.must_choose_permission_mode();
            // A Codex draft whose launch pairs a policy and sandbox that no
            // offered mode names still runs in that pair.
            let mode = modes
                .iter()
                .map(String::as_str)
                .find(|mode| Some(*mode) == chosen)
                .or_else(|| {
                    chosen.filter(|mode| {
                        provider == Provider::Codex && chat::permission_mode::is_codex_pair(mode)
                    })
                })
                .map(|mode| chat::permission_mode::label(provider, mode));
            let known: Option<Cow<'a, str>> = match mode {
                Some(mode) => Some(mode.to_owned().into()),
                None if !must_choose && self.keeps_own_permissions() => {
                    Some(chat::permission_mode::own(provider).into())
                }
                None => None,
            };
            let unheard = known.is_none() && self.settings_unheard();
            let next = self.permission_mode_from_next_turn();
            let (label, name) = if must_choose {
                (
                    known.unwrap_or(Cow::Borrowed("Choose permissions")),
                    "Choose permissions".to_owned(),
                )
            } else if next.is_some() {
                let label = known.unwrap_or(Cow::Borrowed("Permissions"));
                let name = match snapshot.permission_mode.as_deref() {
                    Some(now) => {
                        let now = chat::permission_mode::label(provider, now);
                        format!("Choose permissions, now {now}, next turn {label}")
                    }
                    // No mode stands for what the turn has.
                    None => format!("Choose permissions, next turn {label}"),
                };
                if self.turn_keeps_mode().is_none() {
                    (label, name)
                } else {
                    // What a narrow footer cuts off is the name's end.
                    (format!("Next turn: {label}").into(), name)
                }
            } else {
                let name = known.as_ref().map_or_else(
                    || "Choose permissions".to_owned(),
                    |mode| format!("Choose permissions, now {mode}"),
                );
                let label = known.unwrap_or(Cow::Borrowed("Permissions"));
                (label, name)
            };
            controls.permissions = Some(if transitioning && unheard {
                crate::interaction::tooltip_above(
                    footer_cell(crate::ui_controls::FadeText::caption(label)),
                    UNHEARD_YET,
                )
            } else if transitioning {
                footer_cell(crate::ui_controls::FadeText::caption(label))
            } else {
                let open = self.permission_picker;
                let anchor = widget::button::custom(
                    // Faded rather than wrapped where a narrow footer leaves
                    // the leading group little room; the chevron that says
                    // this is a picker keeps its place either way.
                    crate::ui_controls::trailing(
                        if must_choose {
                            crate::ui_controls::FadeText::caption(label)
                                .class(cosmic::theme::Text::Custom(design::warning_text))
                        } else {
                            crate::ui_controls::FadeText::caption(label)
                        },
                        widget::icon(Icon::ChevronDown.handle()).size(design::COMPACT_ICON_SIZE),
                        step::GAP_XS,
                    ),
                )
                .name(name)
                .id(card_control_id(
                    target.card,
                    super::super::PERMISSION_PICKER_CONTROL,
                ))
                .class(crate::ui_controls::control_style(open, None))
                .padding(CONTROL_PADDING)
                .on_press(action(Action::PermissionPicker(target, !open)));
                let mut tooltip = crate::workspace_widget::shortcut_tooltip_named(
                    crate::workspace_widget::GlobalShortcut::ChatPermissions,
                    shortcuts,
                    "Choose permissions",
                );
                if let Some(keeps) = self.turn_keeps_mode() {
                    tooltip = tooltip.note(keeps);
                }
                if unheard {
                    tooltip = tooltip.note(UNHEARD);
                }
                // A narrower pane has no room for it, and the menu offers the
                // same.
                if fit == FooterFit::Wide && self.offers_edits() && !self.turn_may_edit() {
                    controls.allow_edits = Some(self.allow_edits());
                }
                crate::interaction::menu_tooltip_above(anchor, tooltip, open)
            });
        }
        controls
    }

    /// Whether the turn under way can change files, whatever the next one may.
    fn turn_may_edit(&self) -> bool {
        // A grant to a subagent can hide the parent's own mode.
        let mode = self
            .snapshot
            .permission_mode
            .as_deref()
            .or_else(|| self.snapshot.granted_access.as_ref()?.turn_mode.as_deref());
        self.snapshot.busy
            && mode.is_some_and(|mode| !chat::permission_mode::codex_reads_only(mode))
    }

    /// Lets this read-only Codex chat edit files in one press. Unlike a choice
    /// in the permissions menu, that says nothing of the next chats. It says why
    /// when the chat can't change now.
    pub(super) fn allow_edits(&self) -> Element<'_, Message> {
        let enabled = self.composer_available(false);
        let tip = if enabled {
            format!(
                "Switch this chat to {}: allow changes inside its folder",
                chat::permission_mode::label(Provider::Codex, EDITING_MODE)
            )
        } else {
            permissions::UNAVAILABLE.to_owned()
        };
        let button = widget::button::custom(
            design::caption("Allow edits").wrapping(iced::widget::text::Wrapping::None),
        )
        .name("Allow edits")
        .description(tip.clone())
        .id(card_control_id(self.target.card, ALLOW_EDITS_CONTROL))
        .class(crate::ui_controls::control_style(false, None))
        .padding(CONTROL_PADDING)
        .on_press_maybe(enabled.then(|| action(Action::AllowEdits(self.target))));
        crate::interaction::tooltip_above(button, tip)
    }

    /// A draft starts on the account picked here. A started Claude or Codex
    /// chat goes to it with its next message, and until then shows the account
    /// it will have. Others only show theirs.
    pub(super) fn account_picker<'a>(
        &'a self,
        accounts: ChatAccounts<'a>,
        transitioning: bool,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
    ) -> Element<'a, Message> {
        let target = self.target;
        let open = self.account_picker && !transitioning;
        // A ring or avatar alone says nothing about whose allowance it is,
        // so the name stays beside it down to a split pane. There it is held
        // to the room the model, permission mode and context leave, and cut
        // first; the tightest footer shows the glyph alone, named on hover
        // and to assistive technology.
        let named = fit != FooterFit::Tight;
        let label = || -> Element<'a, Message> {
            let name = crate::ui_controls::FadeText::caption(accounts.current);
            if fit == FooterFit::Wide {
                name.into()
            } else {
                // Cut to a budget, and left out where the room left would
                // show only a faded sliver of it.
                name.limit(fit.label_limit())
                    .least(FOOTER_NAME_LEAST)
                    .into()
            }
        };
        // An unknown figure has the same broken ring as in the list. Keep
        // the avatar for an unknown home or a limit already explained above.
        let gauge = accounts.gauge;
        let unread = accounts
            .choices
            .current_unread()
            .filter(|_| gauge.is_none() && self.said_out_of_usage().is_none());
        let shorter_warning = || -> Option<Element<'a, Message>> {
            if !named || self.said_out_of_usage().is_some() {
                return None;
            }
            let (words, tone) = gauge?.shorter_warning.as_ref()?;
            let text =
                crate::ui_controls::FadeText::caption(words.as_str()).class(tone.text_class());
            Some(if fit == FooterFit::Wide {
                text.into()
            } else {
                text.limit(fit.label_limit())
                    .least(FOOTER_NAME_LEAST)
                    .into()
            })
        };
        let glyph = |passive: bool| -> Element<'a, Message> {
            match gauge {
                Some(gauge) => {
                    crate::ui_controls::budget_radial_toned(gauge.fraction, gauge.tone.ring_tone())
                }
                None if unread.is_some() => crate::ui_controls::unknown_radial(),
                None if passive => crate::ui_controls::passive_icon(
                    Icon::Avatar.handle(),
                    design::COMPACT_ICON_SIZE,
                ),
                None => widget::icon(Icon::Avatar.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            }
        };
        let usage = |tip: crate::interaction::RichTip<'static>| match (gauge, unread) {
            (Some(gauge), _) => gauge.detail(tip),
            (_, Some(reason)) => tip.note(reason.to_owned()),
            _ => tip,
        };
        if transitioning || !(self.choosing() || accounts.movable) || !accounts.choosable {
            // The glyph says nothing to a screen reader and the name beside
            // it may be cut short or left out, so the two are one node that
            // says both, which the tooltip then describes.
            let words = match gauge {
                Some(gauge) => format!("Account: {}, {}", accounts.current, gauge.label),
                None => format!("Account: {}", accounts.current),
            };
            return crate::interaction::tooltip_above(
                footer_cell(crate::ui_controls::labelled(
                    widget::row::with_children(
                        std::iter::once(glyph(true))
                            .chain(named.then(label))
                            .chain(shorter_warning()),
                    )
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                    words,
                )),
                usage(
                    crate::interaction::RichTip::new(accounts.current.to_owned()).note(
                        if self.session.launch.provider == Provider::Antigravity && !self.is_draft() {
                            "Antigravity keeps this chat on its original account. Start a new chat to use another account."
                        } else if !accounts.choosable {
                            "The only account signed in for this agent."
                        } else {
                            match accounts.held {
                                None => MOVES_WHEN_OUT,
                                Some(HeldBy::Conversation) => {
                                    "Pinned to this chat. Start a new one to use another account."
                                }
                                Some(HeldBy::Project) => {
                                    "Chosen for this project, so this chat stays on it. To use another account, start a new one and pick it there."
                                }
                                Some(HeldBy::ProjectElsewhere) => {
                                    "If this account runs out, your next message moves to the one chosen for this project."
                                }
                            }
                        },
                    ),
                ),
            );
        }
        let chevron: Element<'a, Message> = widget::icon(Icon::ChevronDown.handle())
            .size(design::COMPACT_ICON_SIZE)
            .into();
        let anchor = widget::button::custom(
            widget::row::with_children([
                glyph(false),
                // The name gives way where the row is short; the chevron
                // that says this is a picker keeps its place.
                if named {
                    let body: Element<'a, Message> = match shorter_warning() {
                        Some(warning) => widget::row::with_children([label(), warning])
                            .spacing(step::GAP_XS)
                            .align_y(Alignment::Center)
                            .into(),
                        None => label(),
                    };
                    crate::ui_controls::trailing(body, chevron, step::GAP_XS)
                } else {
                    chevron
                },
            ])
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        // The control's name replaces the caption inside it for a screen
        // reader, so it says the account at every width.
        .name(match gauge {
            None => format!("Choose an account, now {}", accounts.current),
            Some(gauge) => format!(
                "Choose an account, now {}, {}",
                accounts.current, gauge.label
            ),
        })
        .id(card_control_id(
            target.card,
            super::super::ACCOUNT_PICKER_CONTROL,
        ))
        .class(crate::ui_controls::control_style(open, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::AccountPicker(target, !open)));
        let tip = crate::workspace_widget::shortcut_tooltip_named(
            crate::workspace_widget::GlobalShortcut::ChatAccount,
            shortcuts,
            "Choose an account",
        );
        // A footer that cuts or hides the name says it whole in the tooltip.
        let tip = if fit == FooterFit::Wide {
            tip
        } else {
            tip.row(crate::interaction::TipRow::new("Account", accounts.current.to_owned()).named())
        };
        let tip = match self.rerouted(&accounts) {
            Some(why) => tip.note(why),
            None => tip,
        };
        let tip = match (accounts.leaves, accounts.held) {
            (Some(last), _) if self.turn_under_way() => tip.note(format!(
                "Your next message after this turn moves the chat here from {last}."
            )),
            (Some(last), _) => tip.note(format!(
                "Your next message moves the chat here from {last}."
            )),
            (None, None) if !self.is_draft() => tip.note(MOVES_WHEN_OUT),
            _ => tip,
        };
        // A move to an account the reader picked keeps the chat there.
        let tip = match (accounts.leaves, accounts.held) {
            (Some(_), Some(HeldBy::Conversation)) => {
                tip.note("The chat then stays on this account, even when it runs out.")
            }
            (None, Some(HeldBy::Conversation)) if !self.is_draft() => tip.note(STAYS_WHEN_OUT),
            _ => tip,
        };
        let anchor = crate::interaction::menu_tooltip_above(anchor, usage(tip), open);
        let choices = open.then(|| {
            // Past a handful, the accounts are quicker named than found: a
            // search leads the list, takes the keyboard as it opens, and
            // narrows the list as it is typed into.
            let query = self.account_query.as_deref();
            let found =
                super::super::matching_accounts(accounts.choices, query.unwrap_or_default());
            // Only a search has a best match, which Enter takes; Enter in an
            // empty one would choose whichever account is listed first.
            let top = query
                .filter(|query| !query.trim().is_empty())
                .and(found.first())
                .map(|(_, choice)| action(Action::ChooseAccount(target, choice.id.clone())));
            let part = |rows| {
                crate::ui_controls::popover_part(
                    widget::column::with_children(rows).spacing(space::XXS),
                    PICKER_INSET,
                )
            };
            let mut parts: Vec<Element<'a, Message>> = Vec::new();
            let mut rows: Vec<Element<'a, Message>> = Vec::with_capacity(found.len() + 3);
            if let Some(query) = query {
                rows.push(
                    crate::ui_controls::field::search("Search accounts", query)
                        .id(card_control_id(
                            target.card,
                            super::super::ACCOUNT_SEARCH_CONTROL,
                        ))
                        .width(Length::Fill)
                        .on_input(move |query| action(Action::AccountQuery(target, query)))
                        .on_focus(action(Action::SearchFocused(target)))
                        .on_submit_maybe(top.clone().map(|choice| move |_: String| choice.clone()))
                        .into(),
                );
                if found.is_empty() {
                    rows.push(
                        widget::container(
                            design::caption("No account matches that.")
                                .class(cosmic::theme::Text::Custom(design::muted_text)),
                        )
                        .padding([step::GAP_XS, step::GAP_S])
                        .into(),
                    );
                }
            }
            let submits = top.is_some();
            let listed = found
                .into_iter()
                .enumerate()
                .map(|(rank, (index, choice))| {
                    let mut row: Vec<Element<'a, Message>> = Vec::new();
                    let ring = match choice.usage_fraction {
                        Some(fraction) => crate::ui_controls::budget_radial_toned(
                            fraction,
                            choice.tone.ring_tone(),
                        ),
                        None => crate::ui_controls::unknown_radial(),
                    };
                    let about = choice
                        .unread
                        .map(str::to_owned)
                        .or_else(|| choice.outlook());
                    row.push(match about {
                        Some(about) => crate::interaction::tooltip_above(ring, about),
                        None => ring,
                    });
                    let mut text: Vec<Element<'a, Message>> =
                        vec![crate::ui_controls::fade_text(choice.label).into()];
                    let mut captions: Vec<Element<'a, Message>> = Vec::new();
                    if !choice.detail.is_empty() {
                        captions.push(
                            design::caption(choice.detail)
                                .class(choice.tone.text_class())
                                .into(),
                        );
                    }
                    if let Some(resets_in) = choice.resets_in {
                        captions.push(crate::interaction::tooltip_above(
                            design::caption(resets_in.text.as_str())
                                .class(cosmic::theme::Text::Custom(design::muted_text)),
                            resets_in.tip.as_str(),
                        ));
                    }
                    if let Some(shorter) = choice.shorter {
                        captions.push(
                            design::caption(shorter.text.as_str())
                                .class(shorter.tone.text_class())
                                .into(),
                        );
                    }
                    if !captions.is_empty() {
                        text.push(
                            widget::row::with_children(captions)
                                .spacing(space::S)
                                .wrap()
                                .vertical_spacing(1)
                                .into(),
                        );
                    }
                    row.push(
                        widget::column::with_children(text)
                            .spacing(1)
                            .width(Length::Fill)
                            .into(),
                    );
                    // The row Enter takes shows its key, as the search's answer.
                    if submits && rank == 0 {
                        row.push(crate::interaction::key_caps(
                            &crate::interaction::KeyChord::new("Enter"),
                        ));
                    }
                    // The account in use is checked; the fill is where the
                    // keyboard and the pointer are.
                    row.push(crate::ui_controls::choice_mark(choice.selected));
                    widget::button::custom(
                        widget::row::with_children(row)
                            .spacing(step::GAP_S)
                            .align_y(Alignment::Center),
                    )
                    .name(choice.label)
                    .id(card_control_id(
                        target.card,
                        &format!("chat-account-choice-{index}"),
                    ))
                    .selected(choice.selected)
                    .class(crate::sidebar::menu_row_style())
                    .padding([step::GAP_XS, step::GAP_S])
                    .width(Length::Fill)
                    .on_press(action(Action::ChooseAccount(target, choice.id.clone())))
                    .into()
                });
            if query.is_some() {
                // Beside a search, the list can be long enough to scroll; the
                // field above it and Manage below stay in place.
                parts.push(part(std::mem::take(&mut rows)));
                parts.push(crate::ui_controls::popover_list(
                    crate::interaction::type_to_search(
                        crate::ui_controls::pointer_moves_focus(
                            widget::column::with_children(listed.collect::<Vec<_>>())
                                .spacing(space::XXS),
                        ),
                        move |text| {
                            action(Action::SearchType(
                                target,
                                super::super::SearchPicker::Account,
                                text,
                            ))
                        },
                    ),
                    card_control_id(target.card, super::super::ACCOUNT_LIST),
                    design::MODEL_POPUP_CEILING,
                    PICKER_INSET,
                ));
            } else {
                rows.extend(listed);
            }
            // The accounts to move to cost this once; staying doesn't.
            if !self.is_draft()
                && let Some(tokens) = self.reread_on_move()
            {
                rows.push(
                    widget::container(
                        design::caption(format!(
                            "Switching rereads {} tokens",
                            super::token_count(tokens)
                        ))
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                    )
                    .padding([step::GAP_XS, step::GAP_S])
                    .into(),
                );
            }
            rows.push(
                widget::button::custom(design::caption("Manage accounts"))
                    .id(card_control_id(target.card, "chat-manage-accounts"))
                    .class(crate::sidebar::menu_row_style())
                    .padding([step::GAP_XS, step::GAP_S])
                    .width(Length::Fill)
                    .on_press(Message::AccountUi(crate::app::account_ui::Action::OpenPane))
                    .into(),
            );
            parts.push(part(rows));
            let rows = crate::ui_controls::popover_parts(
                widget::column::with_children(parts).spacing(space::XXS),
                design::MODEL_POPUP_WIDTH,
                PICKER_INSET,
            );
            // Beside a search the pointer moves the keyboard only within the
            // scrolling list, never out of the search field above it.
            if query.is_some() {
                rows
            } else {
                crate::ui_controls::pointer_moves_focus(rows)
            }
        });
        crate::ui_controls::scrolling_popover(
            anchor,
            choices,
            widget::popover::Position::Top,
            self.picker_close(
                super::super::ACCOUNT_PICKER_CONTROL,
                Action::AccountPicker(target, false),
            ),
        )
    }

    /// Choosing a model by naming it rather than by finding it in a list.
    ///
    /// A dropdown is the right control for a handful of choices and the wrong
    /// one for hundreds. Providers now front models by the dozen - one of
    /// them offers every dated snapshot it has ever published - and a popup
    /// listing all of them left the reader scrolling a wall of near-identical
    /// slugs for one they could have named in three keystrokes. The field
    /// takes focus with the panel, narrows the list as they type, answers
    /// Enter with the top match and Escape by dismissing, so a model can be
    /// changed without the pointer ever entering the list.
    ///
    /// The anchor carries the provider's mark, because a draft's model is
    /// also its choice of agent: the one control says both which model and
    /// whose.
    pub(super) fn model_picker<'a>(
        &'a self,
        label: Cow<'a, str>,
        offers: Vec<Offer<'a>>,
        default_footer: Option<DefaultFooter>,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
    ) -> Element<'a, Message> {
        let target = self.target;
        let open = self.model_picker.is_some();
        let label = if self.fast_mode_on() {
            Cow::Owned(format!("{label} · Fast"))
        } else {
            label
        };
        // An unlisted model is named by its id, which has no bound. Cut, the
        // trailing group stays narrow enough that the footer's leading group
        // keeps a column, and the tooltip says the whole name.
        let tip = crate::workspace_widget::shortcut_tooltip_named(
            crate::workspace_widget::GlobalShortcut::ChatModel,
            shortcuts,
            "Choose a model",
        );
        // The tightest footer cuts the name to the room it has, so it always
        // says the whole of it here.
        let tight = fit == FooterFit::Tight;
        let limit = fit.label_limit();
        let mut tooltip = if tight || label.chars().count() > limit {
            tip.row(crate::interaction::TipRow::new("Model", label.to_string()).named())
        } else {
            tip
        };
        // As the account picker's, the name says the choice at every width.
        let name = if self.model_unheard() {
            tooltip = tooltip.note(UNHEARD);
            "Choose a model".to_owned()
        } else {
            format!("Choose a model, now {label}")
        };
        if !self.is_draft()
            && let Some(choice) = staged_model_choice(&self.snapshot, self.chosen_model())
        {
            tooltip = tooltip.note(format!("{choice} applies from the next turn."));
        }
        // Cut, "Default (Opus" would spend its room on the word that says
        // least.
        let drawn = if tight { without_default(label) } else { label };
        let anchor = widget::button::custom(
            widget::row::with_children([
                widget::icon(crate::ui_controls::provider_icon(
                    self.session.launch.provider,
                ))
                .size(design::COMPACT_ICON_SIZE)
                .into(),
                crate::ui_controls::trailing(
                    crate::ui_controls::FadeText::caption(drawn)
                        .limit(limit)
                        .least(FOOTER_NAME_LEAST),
                    widget::icon(Icon::ChevronDown.handle()).size(design::COMPACT_ICON_SIZE),
                    step::GAP_XS,
                ),
            ])
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name(name)
        .id(card_control_id(
            target.card,
            super::super::MODEL_PICKER_CONTROL,
        ))
        .class(crate::ui_controls::control_style(open, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::ModelPicker(target, !open)));
        let anchor = crate::interaction::menu_tooltip_above(anchor, tooltip, open);
        crate::ui_controls::scrolling_popover(
            anchor,
            self.model_search(offers, default_footer),
            widget::popover::Position::Top,
            self.picker_close(
                super::super::MODEL_PICKER_CONTROL,
                Action::ModelPicker(target, false),
            ),
        )
    }

    /// The provider rail, search field and list, pinned above the status line
    /// the picker sits on, or nothing while the picker is closed.
    ///
    /// A started conversation lists its own provider's models. A draft can
    /// start on any provider, so its rail holds one icon for each and the
    /// list below it shows the provider picked there, opening on the
    /// conversation's own. A search looks across every provider at once,
    /// grouped under each, so nothing hides behind the rail.
    ///
    /// The shared popover anchors this above its control without changing the
    /// transcript's height or scroll position.
    pub(super) fn model_search<'a>(
        &'a self,
        offers: Vec<Offer<'a>>,
        default_footer: Option<DefaultFooter>,
    ) -> Option<Element<'a, Message>> {
        let picker = self.model_picker.as_ref()?;
        let query = picker.query.as_str();
        let provider = self.session.launch.provider;
        let draft = self.choosing();
        let catalog = offers
            .iter()
            .find(|offer| offer.provider == provider)
            .and_then(|offer| offer.catalog);
        let offers = if draft {
            offers
        } else {
            vec![Offer {
                provider,
                models: &self.snapshot.models,
                catalog,
            }]
        };
        let offered =
            |candidate: &Provider| offers.iter().any(|offer| offer.provider == *candidate);
        let browsing = picker
            .provider
            .filter(offered)
            .or_else(|| offered(&provider).then_some(provider))
            .or_else(|| offers.first().map(|offer| offer.provider))
            .unwrap_or(provider);
        let (models, matches) = model_list(
            self.target,
            &offers,
            draft,
            (
                provider,
                (!self.model_unheard())
                    .then(|| self.shown_model())
                    .and_then(|shown| {
                        let listed = shown.model(&self.snapshot);
                        listed.map(|model| model.id.as_str()).or(shown.id)
                    }),
            ),
            query,
            browsing,
        );
        let searching = !query.trim().is_empty();
        let part =
            |content: Element<'a, Message>| crate::ui_controls::popover_part(content, PICKER_INSET);
        let mut pane = Vec::new();
        if draft {
            let heading = if searching {
                "All models"
            } else {
                family_label(browsing)
            };
            let mut bar = vec![
                widget::container(design::body(heading).font(design::section_heading_font()))
                    .padding(iced::Padding::ZERO.left(design::POPOVER_ROW_INSET_X))
                    .width(Length::Fill)
                    .into(),
            ];
            if offers.len() > 1 {
                bar.push(model_rail(
                    self.target,
                    &offers,
                    browsing,
                    searching.then_some(matches.as_slice()),
                ));
            }
            bar.push(
                crate::ui_controls::icon_button(Icon::Plus, "Add provider")
                    .id(card_control_id(self.target.card, "chat-add-provider"))
                    .on_press(Message::AccountUi(
                        crate::app::account_ui::Action::OpenAddMenu,
                    ))
                    .into(),
            );
            pane.push(part(
                widget::row::with_children(bar)
                    .align_y(Alignment::Center)
                    .spacing(space::XS)
                    .into(),
            ));
        }
        pane.push(models);
        let mut settings: Vec<Element<'a, Message>> = Vec::new();
        // The effort and fast mode belong to the conversation's model. Under
        // another provider's models they would read as that provider's, and a
        // level chosen there could be one its models don't offer.
        let own = searching || browsing == provider;
        if own
            && self.snapshot.capabilities.reasoning_selection
            && let Some(model) = self.effort_model()
            && !model.reasoning.is_empty()
        {
            let default_effort = reasoning_default(&self.snapshot, model, catalog);
            settings.push(part(
                widget::container(design::popover_section_label("Reasoning effort"))
                    .padding([0.0, design::POPOVER_ROW_INSET_X])
                    .into(),
            ));
            settings.push(reasoning_control(
                self.target,
                model,
                default_effort,
                (!self.effort_unheard()).then_some(self.shown_model().reasoning),
            ));
        }
        if own && let Some(mode) = &self.snapshot.fast_mode {
            let held = self.holds_choices();
            let available = (!self.disconnected || held)
                && (!self.provider_stopped() || held)
                && self.queued.is_none()
                && (self.snapshot.ready || held)
                && self.snapshot.capabilities.fast_mode
                && self.snapshot.read_only_reason.is_none()
                && mode.changeable();
            let target = self.target;
            let enabled = self.fast_mode_on();
            let label = match mode.state {
                crate::chat::FastModeState::Cooldown => "Fast mode · cooling down",
                _ => "Fast mode",
            };
            settings.push(part(crate::interaction::tooltip(
                widget::container(
                    crate::ui_controls::field::toggle(enabled)
                        .label(label.to_owned())
                        .text_size(crate::design::text_description())
                        .width(Length::Fill)
                        .id(card_control_id(target.card, "chat-fast-mode"))
                        .on_toggle_maybe(available.then_some(move |enabled| {
                            action(Action::Command(target, Command::SetFastMode { enabled }))
                        })),
                )
                .padding([space::XXS, design::POPOVER_ROW_INSET_X]),
                fast_mode_tooltip(mode),
            )));
        }
        if !settings.is_empty() {
            pane.push(part(design::horizontal_rule()));
            pane.push(
                widget::column::with_children(settings)
                    .spacing(space::S)
                    .padding(iced::Padding::from([space::XXS, 0.0]))
                    .into(),
            );
        }
        if own && let Some(footer) = default_footer {
            pane.push(part(design::horizontal_rule()));
            pane.push(part(footer.view(self.target)));
        }
        Some(crate::ui_controls::popover_parts(
            widget::column::with_children(pane).spacing(space::S),
            // The width is stated rather than left to the content:
            // without it the panel spanned the pane and the list
            // became a wall of slugs, and a panel that hugged its
            // widest row would change width with every keystroke.
            if draft {
                design::MODEL_POPUP_WIDTH + MODEL_RAIL_TILE
            } else {
                design::MODEL_POPUP_WIDTH
            },
            PICKER_INSET,
        ))
    }
}

/// Sends what is written about a plan. It says so in words, where a message's
/// own control is an icon: the same box sends either.
pub(super) fn send_changes_control<'a>(
    target: Target,
    enter_sends: bool,
    submit: Action,
) -> Element<'a, Message> {
    let chord = send_chord(enter_sends);
    crate::interaction::tooltip_above(
        crate::ui_controls::button::primary("Send changes")
            .compact()
            .id(card_control_id(target.card, "chat-submit-0"))
            .on_press(action(submit)),
        crate::interaction::RichTip::new("Ask for changes to the plan").shortcut(chord),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::test_support::{laid_out, mounted_chat};

    /// On a narrow composer, unsent-attachment recovery buttons stack beneath
    /// the warning instead of crushing the caption; on a wide composer, they
    /// stay inline on one row.
    #[test]
    fn narrow_unsent_attachments_row_stacks_controls_instead_of_crushing_caption() {
        let (mut app, target, _handle) = mounted_chat(&[]);
        app.leave_attachment_unsent(target.card);
        {
            let runtime = app.chat_runtime_mut(target).expect("chat runtime");
            let unsent = runtime
                .attachment_inserts
                .unsent
                .as_mut()
                .expect("unsent attachment");
            unsent.reason = "The connection dropped.".into();
            unsent.send = Some(PromptMode::Send);
        }
        let runtime = app.chat_runtime(target).expect("chat runtime");
        let renderer = crate::app::tests::headless_renderer();
        let lay_out = |width: f32| {
            let mut element = runtime
                .unsent_attachments_row(target)
                .expect("unsent attachments row");
            laid_out(&mut element, &renderer, iced::Size::new(width, 2000.0)).1
        };

        // Narrow 236px composer content width (260px pane minus padding).
        let narrow = lay_out(236.0);
        let [narrow_label, narrow_again, narrow_discard] = narrow.children() else {
            panic!("expected label, Send again, Discard: {narrow:?}");
        };
        let [_, narrow_caption] = narrow_label.children() else {
            panic!("expected icon and caption: {narrow_label:?}");
        };
        let narrow_label = narrow_label.bounds();
        let narrow_caption = narrow_caption.bounds();
        let narrow_again = narrow_again.bounds();
        let narrow_discard = narrow_discard.bounds();
        assert!(
            narrow_caption.width >= 180.0 && narrow_caption.height > 0.0,
            "warning caption must stay legible at 236px: {narrow_caption:?}"
        );
        assert!(
            narrow_again.y >= narrow_label.y + narrow_label.height,
            "Send again stacks beneath warning: label={narrow_label:?}, again={narrow_again:?}"
        );
        assert!(
            narrow_discard.y >= narrow_label.y + narrow_label.height,
            "Discard stacks beneath warning: label={narrow_label:?}, discard={narrow_discard:?}"
        );
        assert_eq!(narrow_again.x, 0.0);
        assert!(
            narrow_again.x + narrow_again.width <= 236.0 + 0.5,
            "Send again stays within width: {narrow_again:?}"
        );
        assert!(
            narrow_discard.x >= 0.0 && narrow_discard.x + narrow_discard.width <= 236.0 + 0.5,
            "Discard stays within width: {narrow_discard:?}"
        );
        assert!(
            narrow_discard.y >= narrow_again.y + narrow_again.height
                || narrow_discard.x >= narrow_again.x + narrow_again.width,
            "stacked buttons must not overlap: again={narrow_again:?}, discard={narrow_discard:?}"
        );

        // Wide 600px composer: warning and buttons stay inline on one row.
        let wide = lay_out(600.0);
        let [wide_label, wide_again, wide_discard] = wide.children() else {
            panic!("expected label, Send again, Discard: {wide:?}");
        };
        let wide_label = wide_label.bounds();
        let wide_again = wide_again.bounds();
        let wide_discard = wide_discard.bounds();
        assert!(
            wide_label.width >= TRANSFER_MIN_LABEL_WIDTH && wide_label.height > 0.0,
            "{wide_label:?}"
        );
        assert!(
            wide_again.x >= wide_label.x + wide_label.width,
            "Send again sits beside warning: label={wide_label:?}, again={wide_again:?}"
        );
        assert!(
            wide_discard.x >= wide_again.x + wide_again.width,
            "Discard sits beside Send again: again={wide_again:?}, discard={wide_discard:?}"
        );
        assert!(
            wide_discard.x + wide_discard.width <= 600.0 + 0.5,
            "{wide_discard:?}"
        );
        assert!(
            (wide_label.center_y() - wide_again.center_y()).abs() < 0.5
                && (wide_again.center_y() - wide_discard.center_y()).abs() < 0.5,
            "wide row stays vertically centered: label={wide_label:?}, again={wide_again:?}, discard={wide_discard:?}"
        );
        assert!(
            wide.size().height < narrow.size().height,
            "wide single-row ({}) is shorter than narrow stacked ({})",
            wide.size().height,
            narrow.size().height
        );
    }
}
