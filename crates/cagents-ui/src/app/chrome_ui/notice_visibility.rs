//! Acknowledge a notice once its text fits inside the scroll viewport.

use super::{Action, Message};
use cosmic::iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, overlay, renderer,
    widget::{Id, Operation, Tree, tree},
};
use cosmic::iced::{Event, Length, Rectangle, Size, Vector, mouse, window};
use cosmic::{Element, Renderer, Theme};

pub(super) fn observe(
    body: Element<'_, Message>,
    notice: u64,
    enabled: bool,
) -> Element<'_, Message> {
    Element::new(NoticeVisibility {
        body,
        widget_id: Id::new(format!("application-notice-body-{notice}")),
        notice,
        enabled,
    })
}

struct NoticeVisibility<'a> {
    body: Element<'a, Message>,
    widget_id: Id,
    notice: u64,
    enabled: bool,
}

impl Widget<Message, Theme, Renderer> for NoticeVisibility<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<NoticeVisibility<'static>>()
    }

    // Text selection follows its notice when another notice moves the row.
    fn id(&self) -> Option<Id> {
        Some(self.widget_id.clone())
    }

    fn set_id(&mut self, id: Id) {
        self.widget_id = id;
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.body)]
    }

    fn diff(&mut self, tree: &mut Tree) {
        tree.diff_children(&mut [&mut self.body]);
    }

    fn size(&self) -> Size<Length> {
        self.body.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.body.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.body
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if self.enabled
            && matches!(event, Event::Window(window::Event::RedrawRequested(_)))
            && layout.bounds().is_within(viewport)
        {
            // The application owns acknowledgment. A focus change queued
            // before this frame can reject the report, so a later redraw
            // must still report a notice the application considers unread.
            shell.publish(Message::ChromeUi(Action::MergedWorktreeNoticeVisible(
                self.notice,
            )));
        }
        self.body.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.body.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.body
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.body.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Message, Theme, Renderer>> {
        self.body.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }

    fn a11y_nodes(
        &self,
        layout: Layout<'_>,
        tree: &Tree,
        cursor: mouse::Cursor,
    ) -> iced_accessibility::A11yTree {
        self.body
            .as_widget()
            .a11y_nodes(layout, &tree.children[0], cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{NoticeKey, Raised, TransientNotice, tests::context_inspector_test_app};
    use crate::model::WorktreeId;
    use cosmic::Application;
    use cosmic::iced::advanced::widget::operation::{Scrollable, scrollable::AbsoluteOffset};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};

    #[derive(Default)]
    struct Geometry {
        viewport: Option<Rectangle>,
        notices: Vec<(String, Rectangle)>,
        offset: Option<f32>,
    }

    impl Operation for Geometry {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn scrollable(
            &mut self,
            _id: Option<&Id>,
            bounds: Rectangle,
            _content: Rectangle,
            _translation: Vector,
            state: &mut dyn Scrollable,
        ) {
            self.viewport = Some(bounds);
            if let Some(y) = self.offset {
                state.scroll_to(AbsoluteOffset {
                    x: None,
                    y: Some(y),
                });
            }
        }

        fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
            if text.ends_with("merged worktree") {
                self.notices.push((text.to_owned(), bounds));
            }
        }
    }

    #[test]
    fn acknowledging_a_notice_preserves_the_selected_text() {
        use cosmic::iced::advanced::clipboard;
        use cosmic::iced::keyboard;

        #[derive(Default)]
        struct CopiedText(Vec<String>);

        impl Clipboard for CopiedText {
            fn read_text(&self, _: clipboard::Kind, reply: Box<dyn FnOnce(Option<String>) + Send>) {
                reply(None);
            }

            fn write(&mut self, kind: clipboard::Kind, text: String) {
                if matches!(kind, clipboard::Kind::Standard) {
                    self.0.push(text);
                }
            }
        }

        fn command(letter: &str) -> Event {
            let key = keyboard::Key::Character(letter.into());
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Unidentified(
                    keyboard::key::NativeCode::Unidentified,
                ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::COMMAND,
                text: None,
                repeat: false,
            })
        }

        const TEXT: &str = "Changes from the merged worktree";
        let mut app = context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        app.chrome_ui.popup = Some(super::super::Popup::Notices);
        let worktree = WorktreeId::new();
        app.report_notice(TransientNotice {
            merged_worktree_fingerprint: Some("merged-changes".into()),
            ..TransientNotice::warning(Raised::Background, TEXT)
                .with_key(NoticeKey::MergedWorktree(worktree))
        });
        let notice = app.notices.recent().next().unwrap().id;

        let size = Size::new(550.0, 480.0);
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui = UserInterface::build(app.notices_list(), size, Cache::new(), &mut renderer);
        let mut geometry = Geometry::default();
        ui.operate(&renderer, &mut geometry);
        let cursor = mouse::Cursor::Available(geometry.notices[0].1.center());
        let mut copied = CopiedText::default();
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                command("a"),
                command("c"),
                Event::Window(window::Event::RedrawRequested(std::time::Instant::now())),
            ],
            cursor,
            &mut renderer,
            &mut copied,
            &mut messages,
        );
        assert_eq!(copied.0, [TEXT]);
        let cache = ui.into_cache();
        let visible = messages
            .into_iter()
            .find_map(|message| match message {
                Message::ChromeUi(action @ Action::MergedWorktreeNoticeVisible(id))
                    if id == notice =>
                {
                    Some(action)
                }
                _ => None,
            })
            .expect("the visible notice reports its acknowledgment");
        // Focus can be lost before the application receives a report. A
        // focus round trip may complete before another widget tree is built.
        app.refresh_ui.focused = false;
        let _ = app.update_chrome(visible);
        assert!(
            !app.project_ui
                .acknowledged_merged_worktree_notices
                .contains_key(&worktree)
        );
        app.refresh_ui.focused = true;

        let redraw = Event::Window(window::Event::RedrawRequested(std::time::Instant::now()));
        let mut ui = UserInterface::build(app.notices_list(), size, cache, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&redraw),
            cursor,
            &mut renderer,
            &mut copied,
            &mut messages,
        );
        let cache = ui.into_cache();
        assert!(matches!(
            messages.as_slice(),
            [Message::ChromeUi(Action::MergedWorktreeNoticeVisible(id))] if *id == notice
        ));
        let _ = app.update_chrome(Action::MergedWorktreeNoticeVisible(notice));
        assert_eq!(
            app.project_ui.acknowledged_merged_worktree_notices[&worktree],
            "merged-changes"
        );

        let mut ui = UserInterface::build(app.notices_list(), size, cache, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[command("c"), redraw.clone()],
            cursor,
            &mut renderer,
            &mut copied,
            &mut messages,
        );
        assert_eq!(copied.0, [TEXT, TEXT]);
        assert!(
            messages.is_empty(),
            "the acknowledged notice stops reporting"
        );

        let cache = ui.into_cache();

        // Daemon-backed merged-worktree notices also observe visibility and acknowledge in the daemon.
        let daemon_id = uuid::Uuid::new_v4();
        let daemon_wt = std::path::PathBuf::from("/repo/.worktrees/daemon-vis");
        let daemon_wt_id = crate::repository::stable_worktree_id(&daemon_wt);
        let daemon_notice = crate::notifications::Notice {
            id: daemon_id,
            event: crate::notifications::Event::merged_worktree(
                crate::notifications::MergedWorktree {
                    repository: "/repo".into(),
                    worktree: daemon_wt,
                    pull_request_repository: "acme/repo".into(),
                    number: 7,
                    branch: "daemon-vis".into(),
                    reason: crate::notifications::MergedWorktreeReason::Uncommitted,
                },
                "fp-vis".into(),
                None,
            ),
            delivered: true,
            acknowledged: false,
            window: None,
        };
        drop(
            app.update_notifications(crate::app::notification_ui::Action::Snapshot(
                crate::notifications::Snapshot {
                    notices: vec![daemon_notice],
                    diagnostic: None,
                    attended: None,
                },
            )),
        );
        let daemon_entry = app
            .notices
            .recent()
            .find(|entry| entry.notice.key == Some(NoticeKey::MergedWorktree(daemon_wt_id)))
            .expect("daemon notice mirrored")
            .id;
        let mut daemon_ui =
            UserInterface::build(app.notices_list(), size, Cache::new(), &mut renderer);
        let mut daemon_messages = Vec::new();
        let _ = daemon_ui.update(
            std::slice::from_ref(&redraw),
            cursor,
            &mut renderer,
            &mut copied,
            &mut daemon_messages,
        );
        drop(daemon_ui);
        assert!(daemon_messages.iter().any(|message| matches!(
            message,
            Message::ChromeUi(Action::MergedWorktreeNoticeVisible(id)) if *id == daemon_entry
        )));
        let _ = app.update_chrome(Action::MergedWorktreeNoticeVisible(daemon_entry));
        assert!(app.notification_ui.acknowledged_for_test(daemon_id));
        app.report_notice(TransientNotice {
            merged_worktree_fingerprint: Some("other-changes".into()),
            ..TransientNotice::warning(
                Raised::Background,
                "Unrelated changes from a merged worktree",
            )
            .with_key(NoticeKey::MergedWorktree(WorktreeId::new()))
        });
        let mut ui = UserInterface::build(app.notices_list(), size, cache, &mut renderer);
        let _ = ui.update(
            &[command("c")],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut copied,
            &mut messages,
        );
        assert_eq!(copied.0, [TEXT, TEXT, TEXT], "selection follows its notice");

        let cache = ui.into_cache();
        drop(app.update(Message::DismissNotice(notice)));
        let mut ui = UserInterface::build(app.notices_list(), size, cache, &mut renderer);
        let _ = ui.update(
            &[command("c")],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut copied,
            &mut messages,
        );
        assert_eq!(copied.0, [TEXT, TEXT, TEXT], "dismissal clears selection");
    }

    #[test]
    fn the_notices_viewport_reports_only_fully_visible_text() {
        let mut app = context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let mut record = |text: &'static str| {
            app.report_notice(TransientNotice {
                merged_worktree_fingerprint: Some(text.to_owned()),
                ..TransientNotice::warning(Raised::Background, text)
                    .with_key(NoticeKey::MergedWorktree(WorktreeId::new()))
            });
            app.notices.recent().next().unwrap().id
        };
        let offscreen = record("Offscreen merged worktree");
        for _ in 0..5 {
            record("Lower filler");
        }
        let clipped = record("Clipped merged worktree");
        for _ in 0..12 {
            record("Upper filler");
        }

        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui = UserInterface::build(
            app.notices_list(),
            Size::new(550.0, 480.0),
            Cache::new(),
            &mut renderer,
        );
        let mut geometry = Geometry::default();
        ui.operate(&renderer, &mut geometry);
        let viewport = geometry.viewport.unwrap();
        let text = |name| {
            geometry
                .notices
                .iter()
                .find(|(text, _)| text == name)
                .unwrap()
                .1
        };
        let clipped_bounds = text("Clipped merged worktree");
        let offscreen_bounds = text("Offscreen merged worktree");
        let viewport_bottom = viewport.y + viewport.height;
        assert!(clipped_bounds.y > viewport_bottom);
        let offset = clipped_bounds.y + clipped_bounds.height / 2.0 - viewport_bottom;
        assert!(offscreen_bounds.y > offset + viewport_bottom);

        let mut redraw = |offset| {
            let mut scroll = Geometry {
                offset: Some(offset),
                ..Geometry::default()
            };
            ui.operate(&renderer, &mut scroll);
            let mut messages = Vec::new();
            let _ = ui.update(
                &[Event::Window(window::Event::RedrawRequested(
                    std::time::Instant::now(),
                ))],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut messages,
            );
            messages
                .into_iter()
                .filter_map(|message| match message {
                    Message::ChromeUi(Action::MergedWorktreeNoticeVisible(id))
                        if id == clipped || id == offscreen =>
                    {
                        Some(id)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        assert!(
            redraw(offset).is_empty(),
            "the clipped and offscreen notices are unread"
        );
        let fully_visible = offset + clipped_bounds.height / 2.0 + 2.0;
        assert_eq!(redraw(fully_visible), vec![clipped]);
    }
}
