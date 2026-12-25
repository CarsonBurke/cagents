//! A device file copy waiting on the person, in the device dialog: a banner
//! with the choices its notice offers, which the window's notices behind the
//! dialog can't, and the comparison of a conflict's two versions that the
//! person may read before choosing which to keep.
use super::patch::{self, Prepared};
use super::*;
use crate::diff_view::{DiffPalette, DiffRowKind};
use chat_ui::patch_view;
use std::sync::atomic::AtomicU64;

/// Reads outlive the comparison that asked for them, so each belongs to this
/// process rather than to one dialog.
static NEXT_READ: AtomicU64 = AtomicU64::new(1);
/// The focus identity of the control that leaves the comparison.
const LEAVE_ID: &str = "device-dialog.comparison.leave";

/// Where the keyboard starts in an open comparison.
pub(in crate::app) fn comparison_focus() -> widget::Id {
    widget::Id::new(LEAVE_ID)
}
/// About how wide a character of a button's label is, generously, and the
/// padding around it, for whether the comparison's actions fit in a row.
const BUTTON_ADVANCE: f32 = 8.0;
const BUTTON_PADDING: f32 = 2.0 * space::L;

/// A copy in conflict, compared with the device's version in the device
/// dialog, in place of its tools.
pub(in crate::app) struct Comparison {
    id: uuid::Uuid,
    /// The read whose answer it shows next.
    read: u64,
    /// Until the first read answers, nothing.
    prepared: Option<Prepared>,
    view: patch_view::ViewState,
    /// It opened the device dialog, which leaving it closes again.
    opened_dialog: bool,
}

/// The focus identity of the device dialog's banner choice `choice` about
/// the copy `copy`.
pub(in crate::app) fn banner_choice_id(copy: uuid::Uuid, choice: &str) -> String {
    format!("device-dialog.copy.{copy}.{choice}")
}

impl Cagents {
    /// Compares the copy `id`'s versions in the device dialog, opening it if
    /// it was closed.
    pub(super) fn compare_device_copy(&mut self, id: uuid::Uuid) -> Task<Message> {
        if !self
            .external_opens
            .device_copies
            .get(&id)
            .is_some_and(|copy| matches!(copy.state, State::Conflict(_)))
        {
            return Task::none();
        }
        let opened_dialog = match &self.device_ui.comparison {
            Some(comparison) => comparison.opened_dialog,
            None => !self.device_ui.open,
        };
        if !self.device_ui.open {
            // Asked from the window's notices, which the dialog covers.
            self.chrome_ui.close_popup(chrome_ui::Popup::Notices);
            self.open_device_page();
        }
        self.device_ui.comparison = Some(Comparison {
            id,
            read: 0,
            prepared: None,
            view: patch::opened_view(),
            opened_dialog,
        });
        // The control the keyboard was on went with the banner.
        let focused = iced::widget::operation::focus(comparison_focus()).map(cosmic::Action::App);
        Task::batch([self.refresh_device_copy_comparison(id), focused])
    }

    /// Reads the copy `id`'s versions again for its comparison, if it is
    /// compared, off the update thread.
    pub(super) fn refresh_device_copy_comparison(&mut self, id: uuid::Uuid) -> Task<Message> {
        let Some(comparison) = self
            .device_ui
            .comparison
            .as_mut()
            .filter(|comparison| comparison.id == id)
        else {
            return Task::none();
        };
        let Some(copy) = self.external_opens.device_copies.get(&id) else {
            return Task::none();
        };
        // Versions that aren't both text say so in the comparison's place.
        let Some((before, after)) = copy
            .versions()
            .map(|(device, local)| (device.to_owned(), local.to_owned()))
        else {
            return Task::none();
        };
        let read = NEXT_READ.fetch_add(1, Ordering::Relaxed);
        comparison.read = read;
        let before_label = format!("{}'s version", copy.record.device);
        let path = copy.record.path.clone();
        let theme = self.settings.syntax_theme();
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    patch::prepare_texts(
                        before,
                        after,
                        before_label,
                        "This computer's copy".to_owned(),
                        &path,
                        theme,
                    )
                })
                .await
                .ok()
            },
            move |prepared| match prepared {
                Some(prepared) => {
                    cosmic::Action::App(Message::DeviceCopy(Event::Compared { id, read, prepared }))
                }
                None => cosmic::Action::None,
            },
        )
    }

    pub(super) fn device_copy_compared(&mut self, id: uuid::Uuid, read: u64, prepared: Prepared) {
        if let Some(comparison) = self.device_ui.comparison.as_mut()
            && comparison.id == id
            && comparison.read == read
        {
            comparison.prepared = Some(prepared);
        }
    }

    pub(super) fn device_copy_comparison_view(
        &mut self,
        event: patch_view::Event,
    ) -> Task<Message> {
        match self.device_ui.comparison.as_mut() {
            // Named in full, as the dialog names it. The file is in no
            // worktree here.
            Some(Comparison {
                prepared: Some(Prepared::Patch { model, .. }),
                view,
                ..
            }) => model.update(view, event, &patch_view::Place::default()),
            _ => Task::none(),
        }
    }

    /// Leaves the copy's comparison, if the dialog shows it, for what the
    /// dialog showed before, which says so unless the person `chose`; a
    /// dialog the comparison opened closes.
    pub(super) fn leave_device_copy_comparison(
        &mut self,
        id: uuid::Uuid,
        chose: bool,
    ) -> Task<Message> {
        if !self
            .device_ui
            .comparison
            .as_ref()
            .is_some_and(|comparison| comparison.id == id)
        {
            return Task::none();
        }
        let comparison = self.device_ui.comparison.take().expect("just found");
        if !chose && !comparison.opened_dialog {
            if let Some(copy) = self.external_opens.device_copies.get(&id) {
                self.device_ui.notice = Some(format!(
                    "{} now holds {}'s version, so there's nothing to choose.",
                    copy.name, copy.record.device
                ));
            }
            return Task::none();
        }
        if comparison.opened_dialog {
            return self.update_device(device_ui::Action::Close);
        }
        Task::none()
    }

    /// Leaves whatever copy's comparison the dialog shows, for the banner
    /// it was asked from or the dialog it opened.
    pub(in crate::app) fn close_device_copy_comparison(&mut self) -> Task<Message> {
        let Some(id) = self
            .device_ui
            .comparison
            .as_ref()
            .map(|comparison| comparison.id)
        else {
            return Task::none();
        };
        let left = self.leave_device_copy_comparison(id, true);
        if self.device_ui.open {
            return Task::batch([left, self.focus_device_copy_choice(id, "compare")]);
        }
        left
    }

    /// Puts the keyboard, which was on a choice about the copy `chose` that
    /// went with its banner, where [`Self::device_copy_focus_after`] says.
    pub(super) fn refocus_after_device_copy_choice(
        &self,
        chose: uuid::Uuid,
        waiting: &[uuid::Uuid],
    ) -> Task<Message> {
        match self.device_copy_focus_after(chose, waiting) {
            Some(target) => {
                iced::widget::operation::focus(widget::Id::new(target)).map(cosmic::Action::App)
            }
            None => Task::none(),
        }
    }

    /// Where the keyboard goes once a choice about the copy `chose` took its
    /// banner from the device dialog: the first safe choice of the banner that
    /// took its place among those `waiting` showed, or, with none left, the
    /// dialog's directory field. Nowhere while the banner stays, or for a
    /// copy that had none.
    fn device_copy_focus_after(&self, chose: uuid::Uuid, waiting: &[uuid::Uuid]) -> Option<String> {
        if !self.device_ui.open
            || !waiting.contains(&chose)
            || !self.device_copy_choices(chose).is_empty()
        {
            return None;
        }
        let banner = |&id: &uuid::Uuid| {
            if id == chose {
                return None;
            }
            // Never one that throws edits away at a second Return.
            let (_, _, _, choice) = self
                .device_copy_choices(id)
                .into_iter()
                .find(|&(_, _, _, choice)| choice != "discard-confirm")?;
            Some(banner_choice_id(id, choice))
        };
        let position = waiting
            .iter()
            .position(|&id| id == chose)
            .unwrap_or(waiting.len());
        let next = waiting[position..]
            .iter()
            .find_map(banner)
            .or_else(|| waiting[..position].iter().rev().find_map(banner));
        Some(next.unwrap_or_else(|| device_ui::DIRECTORY_ID.to_owned()))
    }

    /// Whether the device dialog shows a copy's comparison in place of its
    /// tools.
    pub(in crate::app) fn device_copy_comparison_shown(&self) -> bool {
        self.device_ui.open
            && !self.device_ui.asks_for_worktree()
            && self
                .device_ui
                .comparison
                .as_ref()
                .is_some_and(|comparison| {
                    self.external_opens
                        .device_copies
                        .get(&comparison.id)
                        .is_some_and(|copy| matches!(copy.state, State::Conflict(_)))
                })
    }

    /// What dismissing the device dialog, with Escape or a click beside it,
    /// does: what the comparison's Back or Close does while it shows one,
    /// and otherwise closes the dialog, when it can close.
    pub(in crate::app) fn device_dialog_dismissal(&self) -> Option<Message> {
        if self.device_copy_comparison_shown() {
            return Some(Message::DeviceCopy(Event::CloseComparison));
        }
        self.device_ui
            .can_close()
            .then_some(Message::Device(device_ui::Action::Close))
    }

    /// The comparison the device dialog shows in place of its tools, `size`
    /// at most.
    pub(in crate::app) fn device_copy_comparison_layout(
        &self,
        size: iced::Size,
    ) -> Option<Element<'_, Message>> {
        let comparison = self.device_ui.comparison.as_ref()?;
        let copy = self.external_opens.device_copies.get(&comparison.id)?;
        if !matches!(copy.state, State::Conflict(_)) {
            return None;
        }
        let device = &copy.record.device;
        let mut header = vec![
            design::heading(copy.name.as_str())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
        ];
        if let Some(directory) = copy
            .record
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            header.push(
                design::caption(directory.display().to_string())
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
        }
        // Neither version is wrong, so each side's lines are told apart by
        // a hue the key names rather than by red and green.
        let counts = comparison.prepared.as_ref().and_then(Prepared::counts);
        let key = widget::flex_row(vec![
            side_key(
                DiffRowKind::Deletion,
                format!("Only in {device}'s version"),
                counts.map(|(_, removed)| removed),
            ),
            side_key(
                DiffRowKind::Addition,
                "Only in this computer's copy".to_owned(),
                counts.map(|(added, _)| added),
            ),
        ])
        .spacing(space::XS as u16)
        .row_spacing(space::XS as u16);
        let explanation = design::body(format!(
            "Keeping {device}'s version loses the lines only in this computer's copy; saving \
             this computer's version loses the lines only in {device}'s version."
        ))
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph);
        let width = size.width.min(patch::MAX_WIDTH);
        let body_width = (width - 2.0 * space::L - design::SCROLLBAR_GUTTER).max(1.0);
        let body: Element<'_, Message> = match (copy.versions(), &comparison.prepared) {
            (Some(_), Some(prepared)) => prepared.view(
                &comparison.view,
                body_width,
                self.settings.syntax_theme(),
                patch_view::Sides::Versions,
                |event| Message::DeviceCopy(Event::CompareView(event)),
            ),
            (Some(_), None) => design::body("Comparing the two versions…").into(),
            (None, _) => design::body(
                "The two versions aren't both text any longer, so they can't be compared.",
            )
            .into(),
        };
        let leave = if comparison.opened_dialog {
            "Close"
        } else {
            "Back"
        };
        let choices = self.device_copy_conflict_choices(comparison.id);
        // About how wide the buttons are: their labels and padding, and the
        // gaps between them.
        let actions_width = std::iter::once(leave)
            .chain(choices.iter().map(|(label, ..)| label.as_str()))
            .map(|label| label.chars().count() as f32 * BUTTON_ADVANCE + BUTTON_PADDING)
            .sum::<f32>()
            + 3.0 * space::S;
        let leave = crate::ui_controls::button::secondary(leave)
            .id(widget::Id::new(LEAVE_ID))
            .on_press(Message::DeviceCopy(Event::CloseComparison))
            .into();
        let choices = choices.into_iter().map(|(label, name, message, _)| {
            crate::ui_controls::button::secondary(label)
                .name(name)
                .on_press(message)
                .into()
        });
        // Where the choices fit beside it, the way out stands apart from
        // them; in a narrow window they wrap under it.
        let actions: Element<'_, Message> = if actions_width <= width - 2.0 * space::L {
            widget::row::with_children(
                std::iter::once(leave)
                    .chain(std::iter::once(
                        widget::Space::new().width(Length::Fill).into(),
                    ))
                    .chain(choices)
                    .collect::<Vec<_>>(),
            )
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into()
        } else {
            widget::flex_row(std::iter::once(leave).chain(choices).collect())
                .spacing(space::S as u16)
                .row_spacing(space::S as u16)
                .into()
        };
        // The title first, which also names the dialog to a screen reader.
        let mut content = vec![
            widget::column::with_children(header)
                .spacing(space::XXS)
                .into(),
        ];
        content.extend(self.device_copies_also_waiting(comparison.id));
        content.extend([key.into(), explanation.into(), body]);
        // However short the window, the choices stay in reach and the rest
        // scrolls.
        Some(dialog_ui::scrolling_surface_with_actions(
            widget::column::with_children(content).spacing(space::M),
            actions,
            width,
            size.height,
        ))
    }

    /// The copies waiting on the person, in the order their banners show.
    pub(super) fn device_copies_waiting(&self) -> Vec<uuid::Uuid> {
        let mut waiting: Vec<_> = self
            .external_opens
            .device_copies
            .iter()
            .map(|(&id, copy)| (copy.name.as_str(), id))
            .filter(|&(_, id)| !self.device_copy_choices(id).is_empty())
            .collect();
        waiting.sort_unstable();
        waiting.into_iter().map(|(_, id)| id).collect()
    }

    /// A line for each copy besides `compared` waiting on the person, which
    /// the comparison would otherwise hide until they leave it: its banner
    /// waits behind Back, and its notice in the window.
    fn device_copies_also_waiting(&self, compared: uuid::Uuid) -> Vec<Element<'_, Message>> {
        self.device_copies_waiting()
            .into_iter()
            .filter(|&id| id != compared)
            .filter_map(|id| {
                let copy = self.external_opens.device_copies.get(&id)?;
                let mut row = vec![
                    crate::ui_controls::passive_icon(
                        crate::ui_controls::Icon::Warning,
                        design::COMPACT_ICON_SIZE,
                    ),
                    design::caption(format!(
                        "{} on {} also needs a choice.",
                        copy.name, copy.record.device
                    ))
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill)
                    .into(),
                ];
                if copy.versions().is_some() {
                    row.push(
                        crate::ui_controls::button::secondary("Compare")
                            .name(format!(
                                "Compare {}'s version of {} with this computer's",
                                copy.record.device, copy.name
                            ))
                            .on_press(Message::DeviceCopy(Event::Compare(id)))
                            .into(),
                    );
                }
                Some(
                    widget::row::with_children(row)
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .into(),
                )
            })
            .collect()
    }

    /// The device dialog's banners for copies waiting on the person or no
    /// longer being watched.
    pub(in crate::app) fn device_copy_banners(&self) -> Vec<Element<'_, Message>> {
        let mut banners: Vec<_> = self
            .device_copies_waiting()
            .into_iter()
            .filter_map(|id| {
                // What the window says, such as why keeping the device's
                // version failed, until it is dismissed.
                let key = NoticeKey::DeviceCopy(id);
                let notice = self
                    .status
                    .as_ref()
                    .filter(|notice| notice.key.as_ref() == Some(&key))
                    .or_else(|| {
                        self.notices
                            .recent()
                            .map(|entry| &entry.notice)
                            .find(|notice| notice.key.as_ref() == Some(&key))
                    })
                    .cloned()
                    .or_else(|| self.device_copy_notice(id))?;
                let severity = notice.severity;
                let choices = self
                    .device_copy_choices(id)
                    .into_iter()
                    .map(|(label, name, message, choice)| {
                        crate::app::notice_surface_action(
                            label,
                            name,
                            widget::Id::new(banner_choice_id(id, choice)),
                            message,
                        )
                    })
                    .collect();
                let mut footer = vec![widget::flex_row(choices).spacing(space::XS as u16).into()];
                if let Some(details) = notice.details {
                    footer.push(crate::app::notice_surface_details(details));
                }
                Some(crate::app::notice_surface_with_footer(
                    severity,
                    crate::app::notice_body(notice.message),
                    None,
                    Some(
                        widget::column::with_children(footer)
                            .spacing(space::XS)
                            .into(),
                    ),
                ))
            })
            .collect();
        banners.extend(self.notices.recent().filter_map(|entry| {
            let notice = &entry.notice;
            matches!(notice.key, Some(NoticeKey::DeviceCopyWatch(_))).then(|| {
                crate::app::notice_surface(
                    notice.severity,
                    crate::app::notice_body(notice.message.as_str()),
                    None,
                )
            })
        }));
        banners
    }
}

/// The key to the side whose lines are drawn as `kind`: its marker and
/// label on their tint, with how many lines it alone holds once that's known.
fn side_key<'a>(kind: DiffRowKind, label: String, lines: Option<u32>) -> Element<'a, Message> {
    let marker = if kind == DiffRowKind::Addition {
        "+"
    } else {
        "−"
    };
    let label = match lines {
        Some(1) => format!("{marker} {label} · 1 line"),
        Some(lines) => format!("{marker} {label} · {lines} lines"),
        None => format!("{marker} {label}"),
    };
    widget::container(design::caption(label))
        .padding([space::XXS, space::XS])
        .class(cosmic::theme::Container::custom(move |theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(
                    DiffPalette::versions(theme).row_background(kind),
                )),
                border: iced::Border {
                    radius: theme.cosmic().corner_radii.radius_s.into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }))
        .into()
}

#[cfg(test)]
mod tests {
    use super::super::tests::writable;
    use super::*;
    use cosmic::iced::futures::StreamExt;

    /// Runs `message`, then what its tasks answer, without awaiting the
    /// tasks those start: a save's would reach for a device.
    async fn round(app: &mut Cagents, message: Message) {
        let task = app.update(message);
        let Some(mut stream) = iced::runtime::task::into_stream(task) else {
            return;
        };
        let mut events = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(Message::DeviceCopy(event))) =
                action
            {
                events.push(event);
            }
        }
        for event in events {
            drop(app.update(Message::DeviceCopy(event)));
        }
    }

    fn counts(app: &Cagents) -> Option<(u32, u32)> {
        app.device_ui
            .comparison
            .as_ref()?
            .prepared
            .as_ref()?
            .counts()
    }

    /// A copy in conflict with `local`, against the device's `theirs`, which
    /// goes with what this answers second.
    fn in_conflict(
        app: &mut Cagents,
        local: &str,
        theirs: &str,
    ) -> (uuid::Uuid, super::super::tests::TestCopy) {
        let test = writable("/remote/project", "notes.txt", "one\n");
        let id = app.watch_device_copy(test.copy.clone(), test.writable.clone(), true);
        std::fs::write(&test.copy, local).unwrap();
        drop(app.update(Message::DeviceCopy(Event::Changed(
            id,
            Change::Holds(local.into()),
        ))));
        let theirs = Base {
            content: theirs.into(),
            revision: crate::fs_safety::FileRevision::of(
                &tempfile::tempfile_in("/var/tmp").unwrap(),
            )
            .unwrap(),
        };
        drop(app.update(Message::DeviceCopy(Event::Sent {
            id,
            content: local.into(),
            sent: Sent::Conflict {
                device: theirs,
                kept: None,
            },
        })));
        (id, test)
    }

    /// Compared from the window's notices, a conflict opens the device
    /// dialog on its two versions, compared again as the copy changes, and
    /// a choice made there closes the dialog it opened.
    #[tokio::test]
    async fn a_conflict_compares_in_the_dialog_it_opens_and_closes() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (id, test) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        assert!(!app.device_ui.open);

        round(&mut app, Message::DeviceCopy(Event::Compare(id))).await;
        assert!(app.device_ui.open);
        assert_eq!(counts(&app), Some((1, 1)));
        assert!(
            app.device_copy_comparison_layout(iced::Size::new(1000.0, 700.0))
                .is_some()
        );

        round(
            &mut app,
            Message::DeviceCopy(Event::Changed(
                id,
                Change::Holds("one\nmine\nmore\n".into()),
            )),
        )
        .await;
        assert_eq!(counts(&app), Some((2, 1)), "compared again");

        std::fs::write(&test.copy, "one\nmine\nmore\n").unwrap();
        round(&mut app, Message::DeviceCopy(Event::KeepLocal(id))).await;
        assert!(app.device_ui.comparison.is_none());
        assert!(!app.device_ui.open, "closed, as it was");

        // So does keeping the device's version, and a conflict that ends by
        // itself.
        let (id, _test) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        round(&mut app, Message::DeviceCopy(Event::Compare(id))).await;
        round(&mut app, Message::DeviceCopy(Event::KeepDevice(id))).await;
        assert!(!app.device_ui.open);
        let (id, _test) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        round(&mut app, Message::DeviceCopy(Event::Compare(id))).await;
        round(
            &mut app,
            Message::DeviceCopy(Event::Changed(id, Change::Holds("one\ntheirs\n".into()))),
        )
        .await;
        assert!(!app.device_ui.open);
    }

    /// While the device dialog is open, a copy waiting on the person shows
    /// there with its choices rather than pointing at the window's notices,
    /// and leaving its comparison returns to the dialog.
    #[tokio::test]
    async fn a_conflict_stays_in_the_open_dialog_with_its_choices() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        app.device_ui.notice = Some("Opened notes.txt".into());
        let (id, _test) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("Opened notes.txt"),
            "the banner says it, beside what else the dialog said"
        );
        assert_eq!(app.device_copy_banners().len(), 1);
        assert!(
            app.status
                .iter()
                .chain(app.notices.recent().map(|entry| &entry.notice))
                .any(|notice| notice.key == Some(NoticeKey::DeviceCopy(id))),
            "the window's notices keep it for once Device closes"
        );

        round(&mut app, Message::DeviceCopy(Event::Compare(id))).await;
        assert_eq!(counts(&app), Some((1, 1)));
        round(&mut app, Message::DeviceCopy(Event::CloseComparison)).await;
        assert!(app.device_ui.comparison.is_none());
        assert!(app.device_ui.open, "back to the dialog");
        assert_eq!(app.device_copy_banners().len(), 1, "still waiting");

        // Ended by itself while compared, the conflict says so where it was.
        let (other, _other) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        round(&mut app, Message::DeviceCopy(Event::Compare(other))).await;
        round(
            &mut app,
            Message::DeviceCopy(Event::Changed(other, Change::Holds("one\ntheirs\n".into()))),
        )
        .await;
        assert!(app.device_ui.comparison.is_none());
        assert_eq!(
            app.device_ui.notice.as_deref(),
            Some("notes.txt now holds the device's version, so there's nothing to choose.")
        );

        // Keeping the device's version, chosen in the banner, answers there,
        // and in the window's notices for once Device closes.
        round(&mut app, Message::DeviceCopy(Event::KeepDevice(id))).await;
        assert!(app.device_copy_banners().is_empty());
        assert!(
            app.status
                .iter()
                .chain(app.notices.recent().map(|entry| &entry.notice))
                .any(|notice| notice.key == Some(NoticeKey::DeviceCopy(id))
                    && notice.message.contains("reload it there"))
        );
        assert!(
            app.device_ui
                .notice
                .as_deref()
                .is_some_and(|notice| notice.starts_with("Kept the device's version of notes.txt")),
            "{:?}",
            app.device_ui.notice
        );
    }

    /// Escape and a click beside the dialog do what the comparison's way out
    /// does: back to the dialog's tools, or closing the dialog it opened.
    #[tokio::test]
    async fn dismissing_a_comparison_leaves_it_as_its_way_out_does() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (id, _test) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        app.device_ui.open = true;
        round(&mut app, Message::DeviceCopy(Event::Compare(id))).await;
        assert!(matches!(
            app.device_dialog_dismissal(),
            Some(Message::DeviceCopy(Event::CloseComparison))
        ));
        drop(app.cancel_form_dialog());
        assert!(app.device_ui.comparison.is_none());
        assert!(app.device_ui.open, "back to the tools");
        assert!(matches!(
            app.device_dialog_dismissal(),
            Some(Message::Device(device_ui::Action::Close))
        ));
        drop(app.cancel_form_dialog());
        assert!(!app.device_ui.open);

        round(&mut app, Message::DeviceCopy(Event::Compare(id))).await;
        assert!(app.device_ui.open);
        drop(app.cancel_form_dialog());
        assert!(app.device_ui.comparison.is_none());
        assert!(!app.device_ui.open, "closed, as it was");
    }

    /// A choice that takes its banner from the dialog moves the keyboard to
    /// the next banner's first choice, then, with none left, to the
    /// directory field. A banner that stays keeps it.
    #[tokio::test]
    async fn a_choice_in_a_banner_moves_the_keyboard_on() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        let (_first, _a) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        let (_second, _b) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        let waiting = app.device_copies_waiting();
        let [chose, other] = waiting[..] else {
            panic!("two banners: {waiting:?}");
        };
        assert_eq!(app.device_copy_focus_after(other, &waiting), None);

        round(&mut app, Message::DeviceCopy(Event::KeepDevice(chose))).await;
        assert_eq!(
            app.device_copy_focus_after(chose, &waiting),
            Some(banner_choice_id(other, "compare"))
        );
        let waiting = app.device_copies_waiting();
        round(&mut app, Message::DeviceCopy(Event::KeepDevice(other))).await;
        assert_eq!(
            app.device_copy_focus_after(other, &waiting).as_deref(),
            Some(device_ui::DIRECTORY_ID)
        );

        // Chosen in a comparison asked from the dialog, which returns to
        // its banners.
        let (compared, _c) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        let (beside, _d) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        round(&mut app, Message::DeviceCopy(Event::Compare(compared))).await;
        let waiting = app.device_copies_waiting();
        round(&mut app, Message::DeviceCopy(Event::KeepDevice(compared))).await;
        assert!(app.device_ui.open && app.device_ui.comparison.is_none());
        assert_eq!(
            app.device_copy_focus_after(compared, &waiting),
            Some(banner_choice_id(beside, "compare"))
        );
        assert_eq!(
            app.device_copy_focus_after(compared, &[]),
            None,
            "a copy without a banner had no choice there"
        );

        // Nor onto a choice that throws edits away at a second Return.
        let (asked, _e) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        app.external_opens
            .device_copies
            .get_mut(&asked)
            .unwrap()
            .state = State::Failed {
            failure: Failure::Refused("refused".into()),
            discard: true,
        };
        let waiting = app.device_copies_waiting();
        round(&mut app, Message::DeviceCopy(Event::KeepDevice(beside))).await;
        assert_eq!(
            app.device_copy_focus_after(beside, &waiting),
            Some(banner_choice_id(asked, "keep-edits"))
        );
    }

    /// The comparison lays out at a narrow window's width, and says which
    /// other copies wait on the person.
    #[tokio::test]
    async fn a_comparison_shows_the_other_banners_at_any_width() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.device_ui.open = true;
        let (compared, _a) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        let (_other, _b) = in_conflict(&mut app, "one\nmine\n", "one\ntheirs\n");
        round(&mut app, Message::DeviceCopy(Event::Compare(compared))).await;
        assert_eq!(app.device_copies_also_waiting(compared).len(), 1);
        for width in [320.0, 600.0, 1200.0] {
            assert!(
                app.device_copy_comparison_layout(iced::Size::new(width, 500.0))
                    .is_some()
            );
        }
    }
}
