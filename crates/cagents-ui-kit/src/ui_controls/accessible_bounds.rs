//! Placing a wrapper's accessible descendants where they are painted.
//!
//! Every widget takes the virtual offset its layout carries off the bounds it
//! reports. A wrapper that hands its descendants a zero offset receives every
//! bound in layout coordinates, and can then clip and translate them all once,
//! at its own boundary.
use cosmic::iced::{Rectangle, Vector};
use iced_accessibility::{A11yNode, A11yTree, accesskit::Rect};

/// A clip spanning `left..right` that leaves the vertical axis unbounded,
/// for a wrapper that hides only what it scrolls out of view horizontally.
pub(crate) fn columns(left: f32, right: f32) -> Rectangle {
    Rectangle {
        x: left,
        y: f32::MIN / 2.0,
        width: right - left,
        height: f32::MAX,
    }
}

/// Moves every node of `accessible`, laid out in layout coordinates, to the
/// screen by `offset`. With a `clip` in the same layout coordinates, a node
/// outside it is hidden and one crossing it keeps only its shown part.
pub fn place(accessible: &mut A11yTree, offset: Vector, clip: Option<Rectangle>) {
    let place_node = |node: &mut A11yNode| {
        let node = node.node_mut();
        let Some(mut bounds) = node.bounds() else {
            return;
        };
        if let Some(clip) = clip {
            bounds.x0 = bounds.x0.max(f64::from(clip.x));
            bounds.y0 = bounds.y0.max(f64::from(clip.y));
            bounds.x1 = bounds.x1.min(f64::from(clip.x + clip.width));
            bounds.y1 = bounds.y1.min(f64::from(clip.y + clip.height));
            if bounds.x1 <= bounds.x0 || bounds.y1 <= bounds.y0 {
                node.set_hidden();
                return;
            }
        }
        let (dx, dy) = (f64::from(offset.x), f64::from(offset.y));
        node.set_bounds(Rect::new(
            bounds.x0 - dx,
            bounds.y0 - dy,
            bounds.x1 - dx,
            bounds.y1 - dy,
        ));
    };
    accessible.root_mut().iter_mut().for_each(place_node);
    accessible.children_mut().iter_mut().for_each(place_node);
}

#[cfg(test)]
mod tests {
    use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, renderer, widget::Tree};
    use cosmic::iced::{Event, Length, Size, Vector};
    use cosmic::{Element, widget};
    use iced_accessibility::accesskit::{Node, NodeId, Rect, Role};

    use crate::ui_controls::{
        accessibility_probe::headless_renderer,
        fade_text,
        field::{InlineChip, TextEditor},
        labeled_controls, pane_toolbar, split_line,
    };
    use crate::workspace_widget::forwarding_test::{Traverse, Visits, leaf};

    /// An editor whose text is only the chip that `content` stands in for.
    fn chip_editor<'a>(
        text: &'a cosmic::iced::widget::text_editor::Content<cosmic::Renderer>,
        content: Element<'a, ()>,
    ) -> Element<'a, ()> {
        TextEditor::new("Message", text)
            .inline_chips(vec![InlineChip {
                token: "[Image 1]".to_owned(),
                label: None,
                width: 40.0,
                element: content,
            }])
            .into()
    }

    fn accessible(element: &mut Element<'_, ()>, scrolled: f32) -> Vec<Node> {
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
        );
        let nodes: Vec<(NodeId, Node)> = element
            .as_widget()
            .a11y_nodes(
                Layout::new(&node).with_virtual_offset(Vector::new(0.0, scrolled)),
                &tree,
                mouse::Cursor::Unavailable,
            )
            .into();
        nodes.into_iter().map(|(_, node)| node).collect()
    }

    fn nodes(element: &mut Element<'_, ()>, scrolled: f32) -> Vec<(Role, Rect)> {
        accessible(element, scrolled)
            .into_iter()
            .filter_map(|node| Some((node.role(), node.bounds()?)))
            .collect()
    }

    /// A chat opens at its newest message, and its scroll bar says it is at
    /// the bottom, as one that starts at the top says it is at the top.
    #[test]
    fn a_scroll_bar_says_how_far_down_it_is() {
        let bar = |anchored_to_bottom: bool| {
            let area = widget::scrollable(widget::text("Inner").height(Length::Fixed(300.0)))
                .height(Length::Fixed(60.0));
            let area = if anchored_to_bottom {
                area.anchor_bottom()
            } else {
                area
            };
            let bar = accessible(&mut area.into(), 0.0)
                .into_iter()
                .find(|node| node.role() == Role::ScrollBar)
                .expect("a scroll bar");
            (
                bar.min_numeric_value(),
                bar.numeric_value(),
                bar.max_numeric_value(),
            )
        };
        assert_eq!(bar(false), (Some(0.0), Some(0.0), Some(100.0)));
        assert_eq!(bar(true), (Some(0.0), Some(100.0), Some(100.0)));
    }

    /// In something scrolled by 30, whatever is in it reports itself 30
    /// higher: text, pictures and what lies in a stack no less than buttons.
    #[test]
    fn everything_in_a_scrolled_area_reports_where_it_is_shown() {
        let text = cosmic::iced::widget::text_editor::Content::with_text("[Image 1]");
        let mut element: Element<'_, ()> = widget::column::with_children([
            chip_editor(&text, widget::button::text("Chip").on_press(()).into()),
            widget::text("Plain").into(),
            fade_text("Faded").accessible_name("Its full name").into(),
            widget::icon::from_name("go-up-symbolic").size(16).into(),
            widget::checkbox(true).on_toggle(|_| ()).into(),
            widget::slider(0..=10, 5, |_| ()).into(),
            cosmic::iced::widget::stack([
                widget::button::text("Under").on_press(()).into(),
                widget::text("Over").into(),
            ])
            .into(),
            split_line(widget::text("Start"), widget::text("End")).into(),
            widget::scrollable(widget::text("Inner").height(Length::Fixed(300.0)))
                .height(Length::Fixed(60.0))
                .into(),
        ])
        .into();
        let still = nodes(&mut element, 0.0);
        let scrolled = nodes(&mut element, 30.0);
        for role in [
            Role::Paragraph,
            Role::Image,
            Role::Button,
            Role::CheckBox,
            Role::Slider,
            Role::ScrollView,
            Role::ScrollBar,
        ] {
            assert!(
                still.iter().any(|(found, _)| *found == role),
                "{role:?} is in {still:?}"
            );
        }
        assert_eq!(still.len(), scrolled.len());
        for ((role, still), (_, scrolled)) in still.iter().zip(&scrolled) {
            assert_eq!(scrolled.y0, still.y0 - 30.0, "{role:?}");
            assert_eq!(scrolled.x0, still.x0, "{role:?}");
        }
    }

    /// What a wrapper holds is told how far it is scrolled whatever it is
    /// asked: a finger's place and a menu's are the window's, not the page's.
    #[test]
    fn what_a_wrapper_holds_knows_how_far_it_is_scrolled() {
        let text = cosmic::iced::widget::text_editor::Content::with_text("[Image 1]");
        let held = || leaf::<()>(Size::new(20.0, 10.0), Vec::new());
        let wrapped: [(&str, bool, (Element<'_, ()>, Visits)); 5] = [
            ("a split line", false, {
                let (held, visits) = held();
                (split_line(held, widget::text("End")).into(), visits)
            }),
            ("a pane's toolbar", true, {
                let (held, visits) = held();
                (pane_toolbar(widget::text("Work")).push(held).into(), visits)
            }),
            ("labelled controls", true, {
                let (held, visits) = held();
                (
                    labeled_controls(widget::text("Name"), [held]).into(),
                    visits,
                )
            }),
            ("a covering layer", true, {
                let (held, visits) = held();
                (
                    crate::interaction::covering_layer(widget::text("Under").into(), held),
                    visits,
                )
            }),
            ("a chip in an editor", true, {
                let (held, visits) = held();
                (chip_editor(&text, held), visits)
            }),
        ];
        let mut renderer = headless_renderer();
        let offset = Vector::new(12.0, 30.0);
        for (wrapper, raises, (mut element, visits)) in wrapped {
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
            );
            let layout = Layout::new(&node).with_virtual_offset(offset);
            let viewport = layout.bounds();
            element
                .as_widget_mut()
                .operate(&mut tree, layout, &renderer, &mut Traverse);
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::CursorLeft),
                layout,
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
            element.as_widget().mouse_interaction(
                &tree,
                layout,
                mouse::Cursor::Unavailable,
                &viewport,
                &renderer,
            );
            element.as_widget().draw(
                &tree,
                &mut renderer,
                &cosmic::Theme::default(),
                &renderer::Style::default(),
                layout,
                mouse::Cursor::Unavailable,
                &viewport,
            );
            element
                .as_widget_mut()
                .overlay(&mut tree, layout, &renderer, &viewport, Vector::ZERO);
            for kind in ["operate", "update", "mouse_interaction", "draw", "overlay"] {
                if kind == "overlay" && !raises {
                    continue;
                }
                let offsets = visits.offsets(kind);
                assert!(!offsets.is_empty(), "{wrapper}: {kind}");
                assert!(
                    offsets.iter().all(|told| *told == offset),
                    "{wrapper}: {kind} told {offsets:?}"
                );
            }
        }
    }

    /// Containers iced builds itself pass on what is in them, where it is shown.
    #[test]
    fn iced_containers_and_rich_text_reach_the_tree() {
        use cosmic::iced::widget::{keyed_column, pin, responsive, rich_text, span};
        let mut element: Element<'_, ()> = widget::column::with_children([
            keyed_column([
                (1u8, widget::text("Approve this automation?").into()),
                (2, widget::button::text("Approve").on_press(()).into()),
            ])
            .into(),
            rich_text::<(), (), _, _>([span("Keep "), span("going")]).into(),
            widget::container(pin(widget::text("Pinned")).x(10).y(20))
                .height(Length::Fixed(60.0))
                .into(),
            widget::container(responsive(|_| widget::text("Measured").into()))
                .height(Length::Fixed(40.0))
                .into(),
        ])
        .into();
        let still = accessible(&mut element, 0.0);
        let scrolled = accessible(&mut element, 30.0);
        for label in [
            "Approve this automation?",
            "Keep going",
            "Pinned",
            "Measured",
        ] {
            assert_eq!(
                still
                    .iter()
                    .filter(|node| node.label() == Some(label))
                    .count(),
                1,
                "{label}"
            );
        }
        assert!(still.iter().any(|node| node.role() == Role::Button));
        assert_eq!(still.len(), scrolled.len());
        for (still, scrolled) in still.iter().zip(&scrolled) {
            let (Some(still), Some(scrolled)) = (still.bounds(), scrolled.bounds()) else {
                continue;
            };
            assert_eq!(scrolled.y0, still.y0 - 30.0);
        }
    }
}
