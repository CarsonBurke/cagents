//! A device file copy waiting on the person, in the device dialog: a banner
//! with the choices its notice offers, which the window's notices behind the
//! dialog can't, and the comparison of a conflict's two versions that the
//! person may read before choosing which to keep.
use super::*;
use crate::app::device_ui::diff::{self, Prepared};
use chat_ui::patch_view;
use std::sync::atomic::AtomicU64;

/// Reads outlive the comparison that asked for them, so each belongs to this
/// process rather than to one dialog.
static NEXT_READ: AtomicU64 = AtomicU64::new(1);
/// About how wide a character of the comparison's explanation is, and how
/// tall its lines are, for the room its scrolled region leaves it.
const EXPLANATION_ADVANCE: f32 = 7.5;
const EXPLANATION_LINE_HEIGHT: f32 = 20.0;
/// The focus identity of the control that leaves the comparison.
const LEAVE_ID: &str = "device-dialog.comparison.leave";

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
            view: diff::opened_view(),
            opened_dialog,
        });
        // The control the keyboard was on went with the banner.
        let focused =
            iced::widget::operation::focus(widget::Id::new(LEAVE_ID)).map(cosmic::Action::App);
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
        let Some(copy) = self.device_copies.get(&id) else {
            return Task::none();
        };
        // A copy that isn't text says so in the comparison's place.
        let (State::Conflict(device), Change::Text(local)) = (&copy.state, &copy.local) else {
            return Task::none();
        };
        let read = NEXT_READ.fetch_add(1, Ordering::Relaxed);
        comparison.read = read;
        let before = device.text.clone();
        let after = local.clone();
        let before_label = format!("{}'s version", copy.record.device);
        let path = copy.record.path.clone();
        let theme = self.settings.editor_syntax_theme;
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    diff::prepare_texts(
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

    pub(super) fn device_copy_comparison_view(&mut self, event: patch_view::Event) {
        if let Some(comparison) = self.device_ui.comparison.as_mut() {
            comparison.view.apply(event);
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
            if let Some(copy) = self.device_copies.get(&id) {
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
    pub(super) fn close_device_copy_comparison(&mut self) -> Task<Message> {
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

    /// The comparison the device dialog shows in place of its tools, `size`
    /// at most.
    pub(in crate::app) fn device_copy_comparison_layout(
        &self,
        size: iced::Size,
    ) -> Option<Element<'_, Message>> {
        let comparison = self.device_ui.comparison.as_ref()?;
        let copy = self.device_copies.get(&comparison.id)?;
        if !matches!(copy.state, State::Conflict(_)) {
            return None;
        }
        let device = &copy.record.device;
        let mut context = Vec::with_capacity(3);
        if let Some(directory) = copy
            .record
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            context.push(directory.display().to_string());
        }
        context.push(format!("{device}'s version → this computer's copy"));
        if let Some((added, removed)) = comparison.prepared.as_ref().and_then(Prepared::counts) {
            context.push(format!("+{added} −{removed}"));
        }
        let header = widget::column::with_children(vec![
            design::heading(copy.name.as_str())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
            design::caption(context.join(" · "))
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
        ])
        .spacing(space::XXS);
        let explanation = format!(
            "Lines marked + are only in this computer's copy, and lines marked − only in \
             {device}'s version. Keeping {device}'s version loses the + lines; saving this \
             computer's version loses the − lines."
        );
        let explanation_len = explanation.chars().count();
        let explanation =
            design::body(explanation).wrapping(iced::widget::text::Wrapping::WordOrGlyph);
        let width = size.width.min(diff::MAX_WIDTH);
        let body_width = (width - 2.0 * space::L - design::SCROLLBAR_GUTTER).max(1.0);
        let body: Element<'_, Message> = match (&copy.local, &comparison.prepared) {
            (Change::Text(_), Some(prepared)) => prepared.view(
                &comparison.view,
                body_width,
                self.settings.editor_syntax_theme,
                |event| Message::DeviceCopy(Event::CompareView(event)),
            ),
            (Change::Text(_), None) => design::body("Comparing the two versions…").into(),
            (_, _) => design::body(
                "This computer's copy no longer holds text, so the versions can't be compared.",
            )
            .into(),
        };
        let leave = if comparison.opened_dialog {
            "Close"
        } else {
            "Back"
        };
        let mut actions: Vec<Element<'_, Message>> = vec![
            crate::ui_controls::button::secondary(leave)
                .id(widget::Id::new(LEAVE_ID))
                .on_press(Message::DeviceCopy(Event::CloseComparison))
                .into(),
            widget::Space::new().width(Length::Fill).into(),
        ];
        actions.extend(
            self.device_copy_conflict_choices(comparison.id)
                .into_iter()
                .map(|(label, name, message, _)| {
                    crate::ui_controls::button::secondary(label)
                        .name(name)
                        .on_press(message)
                        .into()
                }),
        );
        // About how many lines the explanation wraps to at this width.
        let lines = (explanation_len as f32 * EXPLANATION_ADVANCE / (width - 2.0 * space::L))
            .ceil()
            .max(1.0);
        let height =
            (size.height - diff::CHROME_HEIGHT - lines * EXPLANATION_LINE_HEIGHT - space::M)
                .max(120.0);
        Some(dialog_ui::surface(
            widget::column::with_children(vec![
                header.into(),
                explanation.into(),
                dialog_ui::scrolled_region(body, height),
                widget::row::with_children(actions)
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into(),
            ])
            .spacing(space::M),
            width,
        ))
    }

    /// The device dialog's banners: one for each copy waiting on the person,
    /// saying what its notice in the window says, with its choices.
    pub(in crate::app) fn device_copy_banners(&self) -> Vec<Element<'_, Message>> {
        let mut waiting: Vec<_> = self
            .device_copies
            .iter()
            .map(|(&id, copy)| (copy.name.as_str(), id))
            .filter(|&(_, id)| !self.device_copy_choices(id).is_empty())
            .collect();
        waiting.sort_unstable();
        waiting
            .into_iter()
            .filter_map(|(_, id)| {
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
                            severity,
                            label,
                            name,
                            widget::Id::new(banner_choice_id(id, choice)),
                            message,
                        )
                    })
                    .collect();
                let mut footer = vec![widget::flex_row(choices).spacing(space::XS as u16).into()];
                if let Some(details) = notice.details {
                    footer.push(crate::app::notice_surface_details(severity, details));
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
                    false,
                ))
            })
            .collect()
    }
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
            Change::Text(local.into()),
        ))));
        let theirs = Base {
            text: theirs.into(),
            revision: crate::fs_safety::FileRevision::of(
                &tempfile::tempfile_in("/var/tmp").unwrap(),
            )
            .unwrap(),
        };
        drop(app.update(Message::DeviceCopy(Event::Sent {
            id,
            content: local.into(),
            sent: Sent::Conflict(theirs),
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
            Message::DeviceCopy(Event::Changed(id, Change::Text("one\nmine\nmore\n".into()))),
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
            Message::DeviceCopy(Event::Changed(id, Change::Text("one\ntheirs\n".into()))),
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
            Message::DeviceCopy(Event::Changed(other, Change::Text("one\ntheirs\n".into()))),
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
}
