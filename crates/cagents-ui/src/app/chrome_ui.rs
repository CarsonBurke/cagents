use super::*;
use crate::interaction::tooltip;

/// A tab's status line and the mark it shows in place of the card's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TabStatus {
    pub(super) label: Cow<'static, str>,
    pub(super) mark: TabMark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TabMark {
    /// Work is under way.
    Spinner,
    /// The pane can't show what it holds.
    Warning,
    /// The card's own mark: the status is news, not trouble.
    Own,
}

mod notice_visibility;

/// What a tab spends beside its title at its natural width: its frame and
/// mark, then room for a close control, a chat switch and an attention mark
/// with its count, so none of them cuts into a title the tab was sized for.
const TAB_CHROME_WIDTH: f32 = 4.0 * space::XS
    + design::ROW_ICON_SIZE as f32
    + space::S
    + 2.0 * (design::PRIMARY_CONTROL_SIZE + space::XXS)
    + 40.0;

/// Shape once when cached chrome changes, with the same font and size as the tab.
pub(super) fn measure_tab_title(title: &str) -> f32 {
    use iced::{
        Pixels, Size,
        advanced::text::{self, Paragraph as _},
    };
    let paragraph = <cosmic::Renderer as text::Renderer>::Paragraph::with_text(text::Text {
        content: title,
        bounds: Size::new(f32::INFINITY, f32::INFINITY),
        size: Pixels(design::TEXT_BODY),
        line_height: text::LineHeight::Absolute(Pixels(design::LINE_BODY)),
        font: cosmic::font::default(),
        align_x: text::Alignment::Left,
        align_y: iced::alignment::Vertical::Top,
        shaping: text::Shaping::default(),
        wrapping: text::Wrapping::None,
        ellipsize: text::Ellipsize::None,
    });
    paragraph.min_bounds().width
}

#[derive(Debug, Default)]
pub(super) struct State {
    pub(super) hovered_tab: Option<CardId>,
    /// Where `hovered_tab` sits in the strip, so the tab that takes its
    /// place under the pointer when it closes can be hovered in its stead.
    hovered_slot: Option<usize>,
    pub(super) closing_group: Vec<CardId>,
    pub(super) user_titles: crate::revision::Revisioned<HashMap<CardId, String>>,
    /// Panes whose name the registry has held while this window watched. A
    /// registry pane without a name then had it cleared, which this window
    /// takes, rather than never received it, which this window publishes
    /// again (#3032, #3085).
    pub(super) published_titles: HashSet<CardId>,
    /// Names agents gave panes, as the registry holds them. A person's name
    /// in `user_titles` shows over one; the pane's own title shows without
    /// either. Never saved: the registry gives them back on every start.
    pub(super) agent_names: crate::revision::Revisioned<HashMap<CardId, String>>,
    /// Accepted spawn labels, read without loading a provider conversation.
    pub(super) agent_labels: HashMap<crate::model::AgentId, String>,
    /// Only the exact managed process keeps its spawn label over provider titles.
    pub(super) agent_title_sources: HashMap<CardId, crate::agent_execution::HostedSession>,
    pub(super) terminal_ordinals: HashMap<CardId, u32>,
    pub(super) terminal_next_ordinals: HashMap<PathBuf, u32>,
    /// Structural revision for which terminal numbers are assigned and pruned.
    pub(super) terminal_ordinals_revision: Option<u64>,
    /// What each terminal tab whose number could show is titled, from
    /// which `ambiguous_terminals` is found.
    pub(super) terminal_titles: HashMap<CardId, super::TerminalTabTitle>,
    /// Terminal tabs titled as another in their scope is, which alone show
    /// their number: on a tab whose title tells it apart, a number reads as
    /// a count ("4 fish") rather than which one it is.
    pub(super) ambiguous_terminals: HashSet<CardId>,
    /// Tab visibility follows pane focus even when a creation path already
    /// updated durable focus before applying its viewport changes.
    pub(super) tabs_focus: Option<CardId>,
    rename: Option<(RenameTarget, String)>,
    pub(super) workspace_preview: Option<SidebarAction>,
    /// When the hold that opened the workspace switcher began, which names
    /// the hold to the messages and timers that belong to it.
    pub(super) workspace_preview_since: Option<Instant>,
    /// Where the switcher's list was last scrolled to, so following the
    /// selection moves it no further than the selection requires.
    pub(super) workspace_switcher_scroll: f32,
    pub(super) workspace_switcher_rows: Vec<workspace_switcher::Row>,
    /// The panes of the workspace the switcher highlights.
    pub(super) workspace_switcher_panes: workspace_switcher::Panes,
    /// The highlighted workspace, once the selection has rested on it long
    /// enough to bring its pane up for the preview.
    pub(super) workspace_switcher_rested: Option<WorkspaceDestination>,
    /// When the selection last moved, while a timer waits to see it rest.
    pub(super) workspace_switcher_moved: Option<Instant>,
    /// Where the pointer was first found over the switcher, until it is
    /// seen to move: see [`workspace_switcher::Pointer`].
    pub(super) workspace_switcher_pointer: workspace_switcher::Pointer,
    /// The switcher's row the pointer is over.
    pub(super) workspace_switcher_hovered: Option<usize>,
    /// The pane brought up to be shown live in the switcher, whose
    /// visibility is put back once the switcher no longer shows it.
    pub(super) workspace_switcher_preview: Option<CardId>,
    pub(super) projects_collapsed: bool,
    popup: Option<Popup>,
    /// The open popup opened by itself, such as the phone's for a pairing
    /// that arrived, and so never took the keyboard from wherever the
    /// reader is: their keys, Escape and Tab included, still go there.
    popup_opened_itself: bool,
    /// The pane the notices popup was opened for, rather than from its
    /// control, where dismissing it returns the keyboard.
    notices_for: Option<CardId>,
    attention_page: usize,
    focus_index: usize,
    /// The shell's own Tab traversal, set aside while a popup owns Tab: the
    /// two would each move focus on one key press, and whichever landed last
    /// won.
    restore_keyboard_nav: Option<bool>,
    /// Last reported horizontal offset of the tab strip.
    ///
    /// The native scrollable only accepts absolute offsets, so revealing a tab
    /// without knowing where the strip already sits means every reveal snaps
    /// the tab to the viewport edge - including a reveal triggered by merely
    /// hovering an already-visible tab under focus-follows-mouse.
    tabs_offset: f32,
    /// How wide the header last laid the strip out. The tabs fill it once
    /// they shrink, so the room they share comes from the layout rather than
    /// from a reckoning of the header's other controls, which put the new
    /// tab control out of view whenever it ran long.
    tabs_strip_width: Option<f32>,
    /// The width the tabs shared when the pointer came over the strip, and
    /// which tabs shared it. A close or a retitle under the pointer keeps it,
    /// so the next tab's close control comes to rest where the pointer is,
    /// until the pointer leaves the strip.
    tabs_hold: crate::interaction::hover_hold::Hold<
        crate::interaction::hover_hold::HeldWidth<crate::model::CardId>,
    >,
    /// The notices control kept on screen, at this severity, for the frame
    /// after the last notice went: long enough to learn whether it held the
    /// keyboard, which would otherwise go nowhere with it.
    retiring_notice_control: Option<NoticeSeverity>,
}

#[cfg(test)]
mod tests {
    fn pane_menu_labels(app: &crate::app::Cagents, card: CardId) -> Vec<String> {
        app.pane_menu_entries(card)
            .into_iter()
            .filter_map(|entry| match entry {
                widget::menu::Item::Button(label, _, _) => Some(label),
                _ => None,
            })
            .collect()
    }

    /// An application page's tab menu closes it like any pane, and offers
    /// nothing that has no meaning for a page: no copy of it, no folder path,
    /// no place in Projects and no channel to move it to (#5551).
    #[test]
    fn an_application_pages_tab_menu_offers_only_what_applies_to_it() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let terminal = app.workspace.focused().unwrap();
        assert!(pane_menu_labels(&app, terminal).contains(&"Clone pane".to_owned()));
        for kind in [
            CardKind::Settings,
            CardKind::Accounts,
            CardKind::Automations,
            CardKind::Work,
        ] {
            drop(app.open_utility_card(kind.clone()));
            let page = app.utility_card(&kind).unwrap();
            let labels = pane_menu_labels(&app, page);
            for absent in ["Clone pane", "Copy path", "Reveal in Projects", "Move to"] {
                assert!(
                    !labels.iter().any(|label| label.starts_with(absent)),
                    "{kind:?} offers {absent}: {labels:?}"
                );
            }
            assert_eq!(labels.last().map(String::as_str), Some("Close pane"));
        }
    }

    /// A close that starts under a rename would have its message dropped, so the
    /// pane stays queued until the rename ends.
    #[test]
    fn a_rename_holds_the_close_queue_until_it_ends() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.queue_card_close(card, false);
        app.chrome_ui.rename = Some((RenameTarget::Pane(card), String::new()));
        drop(app.next_queued_card_close());
        assert_eq!(app.queued_card_closes.len(), 1);

        app.chrome_ui.rename = None;
        drop(app.next_queued_card_close());
        assert!(app.queued_card_closes.is_empty());
    }

    #[test]
    fn attention_popup_pages_unique_incidents_and_survives_an_empty_project_list() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.sidebar_model.projects.clear();
        app.workspace_model.identity = uuid::Uuid::new_v4();
        drop(app.update_chrome(Action::ToggleAttention));
        assert!(app.attention_is_open());
        assert_eq!(app.popup_focus_ring(Popup::Attention), ["attention.close"]);
        let target = crate::model::TerminalId::new();
        for index in 0..21 {
            app.notification_ui
                .snapshot
                .notices
                .push(crate::notifications::Notice {
                    id: uuid::Uuid::new_v4(),
                    event: crate::notifications::Event::session(
                        target,
                        crate::agent::Provider::Codex,
                        "/tmp/toy".into(),
                        crate::notifications::Evidence {
                            key: format!("incident-{index}"),
                            kind: crate::notifications::Kind::Succeeded,
                        },
                    ),
                    delivered: false,
                    acknowledged: false,
                    window: None,
                });
        }
        let proof = HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("attention-pages"),
            boot_id: crate::model::BootId::new("attention-pages"),
            host_incarnation: crate::model::HostIncarnation::new("attention-pages"),
        };
        drop(app.update_notifications(notification_ui::Action::HostBound(proof)));
        let snapshot = app.notification_ui.snapshot.clone();
        drop(app.update_notifications(notification_ui::Action::Snapshot(snapshot)));
        let duplicate = app.notification_ui.snapshot.notices[0].clone();
        app.notification_ui.snapshot.notices.push(duplicate);
        let first = app.popup_focus_ring(Popup::Attention);
        assert_eq!(first.len(), 22, "close, twenty incident actions, more");
        assert_eq!(
            first
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            first.len()
        );
        assert_eq!(first.last().unwrap(), "attention.next");
        drop(app.update_chrome(Action::AttentionPage(1)));
        let last = app.popup_focus_ring(Popup::Attention);
        assert_eq!(last.len(), 3, "close, last incident, previous");
        assert_eq!(last.last().unwrap(), "attention.previous");
        app.notification_ui.snapshot.notices.clear();
        assert_eq!(app.popup_focus_ring(Popup::Attention), ["attention.close"]);
        drop(app.update_chrome(Action::Close));
        assert!(!app.attention_is_open());
        app.settings_reset_confirm = true;
        drop(app.update_chrome(Action::ToggleAttention));
        assert!(
            !app.attention_is_open(),
            "a modal keeps its existing keyboard owner"
        );
    }

    /// The header `app` mounts in a window `width` wide: the bounds of its
    /// identified containers and focusable controls, and of the tab strip's
    /// scrolling viewport.
    fn mounted_header(
        app: &Cagents,
        width: f32,
    ) -> (HashMap<String, iced::Rectangle>, iced::Rectangle) {
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree, operation::Focusable},
        };
        use iced::{Rectangle, Size};
        struct Bounds(HashMap<String, Rectangle>, Option<Rectangle>);
        impl Operation for Bounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn container(&mut self, id: Option<&widget::Id>, bounds: Rectangle) {
                if let Some(id) = id {
                    self.0.insert(id.to_string(), bounds);
                }
            }
            fn scrollable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: Rectangle,
                _: Rectangle,
                _: iced::Vector,
                _: &mut dyn iced::advanced::widget::operation::Scrollable,
            ) {
                if id == Some(&widget::Id::new("workspace.tabs")) {
                    self.1 = Some(bounds);
                }
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: Rectangle,
                _: &mut dyn Focusable,
            ) {
                if let Some(id) = id {
                    self.0.insert(id.to_string(), bounds);
                }
            }
        }
        let renderer = super::super::tests::headless_renderer();
        let mut element = app.workspace_chrome(widget::Space::new().height(Length::Fill).into());
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::new(width, 600.0), Size::new(width, 600.0)),
        );
        let mut bounds = Bounds(HashMap::new(), None);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut bounds);
        (bounds.0, bounds.1.expect("native tab viewport"))
    }

    #[test]
    fn narrow_header_mounts_four_complete_tabs() {
        for width in [640.0, 900.0] {
            let app = tab_fixture(30, width);
            let (bounds, viewport) = mounted_header(&app, width);
            let visible = app
                .workspace
                .order()
                .filter(|id| {
                    let tab = bounds[&card_control_id(*id, "tab").to_string()];
                    tab.x >= viewport.x && tab.x + tab.width <= viewport.x + viewport.width + 0.1
                })
                .count();
            assert!(
                visible >= 4,
                "only {visible} complete tabs fit in {viewport:?}"
            );
        }
    }

    #[test]
    fn the_strips_width_is_taken_while_a_dialog_is_open() {
        // The sensor reports a width once, so one reported under a dialog
        // must not be dropped for the strip to come back right after it.
        let mut app = tab_fixture(7, 1_400.0);
        app.settings_reset_confirm = true;
        assert!(app.modal_is_open());
        let (task, projection) = app.update_chrome_ui(Action::TabsMeasured(900.0));
        drop(task);
        assert_eq!(projection, Some(Projection::Unchanged));
        assert_eq!(
            app.tab_strip_geometry().0,
            900.0 - design::PRIMARY_CONTROL_SIZE
        );
    }

    #[test]
    fn a_full_row_fills_the_mounted_strip_and_keeps_the_new_tab_control_in_view() {
        for width in [1_400.0, 2_500.0] {
            let mut app = tab_fixture(7, width);
            for card in app.durable.cards.iter() {
                app.chrome_ui
                    .user_titles
                    .insert(card.id, "A long conversation title for a tab".into());
            }
            drop(app.sync_chrome());
            // The header reports the strip's width on its first layout.
            let (_, viewport) = mounted_header(&app, width);
            drop(app.update_chrome(Action::TabsMeasured(viewport.width)));
            let (bounds, viewport) = mounted_header(&app, width);
            let new_tab = bounds[&widget::Id::new(TOOLBAR_FOCUS_ID).to_string()];
            let end = viewport.x + viewport.width;
            assert!(
                new_tab.x + new_tab.width <= end + 0.1,
                "{width}: the new tab control ends at {}, past the strip's {end}",
                new_tab.x + new_tab.width
            );
            // And the strip is filled up to its trailing inset, not left
            // part empty.
            assert!(
                end - (new_tab.x + new_tab.width) < crate::tab_strip::EDGE_INSET + 0.5,
                "{width}: {} px of the strip left empty",
                end - (new_tab.x + new_tab.width)
            );
        }
    }

    fn tab_fixture(count: usize, width: f32) -> Cagents {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let cards: Vec<_> = (0..count)
            .map(|_| super::super::tests::terminal_card_state())
            .collect();
        let durable = Arc::make_mut(&mut app.durable);
        durable.focused = cards.first().map(|card| card.id);
        durable.cards = cards.into();
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(width);
        drop(app.sync_chrome());
        app
    }

    /// Removes the last shown tab, as closing it does.
    fn close_last_tab(app: &mut Cagents) {
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.remove(durable.cards.len() - 1);
        let width = app.workspace.viewport_width();
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(width);
        drop(app.sync_chrome());
    }

    #[test]
    fn tabs_keep_their_width_under_the_pointer_until_it_leaves() {
        // Long titles overflow five tabs at this width, so they shrink to
        // share it; one close later they would widen.
        let mut app = tab_fixture(5, 1100.0);
        for card in app.durable.cards.iter() {
            app.chrome_ui
                .user_titles
                .insert(card.id, "A long conversation title".into());
        }
        drop(app.sync_chrome());
        let (_, compact) = app.tab_strip_geometry();
        assert!(compact < measure_tab_title("A long conversation title") + TAB_CHROME_WIDTH);
        drop(app.update_chrome(Action::TabsHover(true)));
        let mut live = compact;
        while live == compact && app.workspace.shown().count() > 1 {
            close_last_tab(&mut app);
            live = app.live_tab_strip_geometry().1;
            assert_eq!(
                app.tab_strip_geometry().1,
                compact,
                "a close keeps the width"
            );
        }
        assert!(live > compact, "the row would have widened");
        // A retitle under the pointer is held too.
        let first = app.durable.cards[0].id;
        app.chrome_ui.user_titles.insert(first, "W".into());
        drop(app.sync_chrome());
        assert_eq!(app.tab_strip_geometry().1, compact);
        drop(app.update_chrome(Action::TabsHover(false)));
        assert_eq!(app.tab_strip_geometry(), app.live_tab_strip_geometry());
    }

    #[test]
    fn a_new_tab_under_the_pointer_takes_a_fresh_hold() {
        let mut app = tab_fixture(2, 1600.0);
        drop(app.update_chrome(Action::TabsHover(true)));
        Arc::make_mut(&mut app.durable)
            .cards
            .push(super::super::tests::terminal_card_state());
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1600.0);
        drop(app.sync_chrome());
        // The strip makes room for the new tab, and the pointer, still on
        // it, holds it afresh at that width.
        assert_eq!(app.tab_strip_geometry(), app.live_tab_strip_geometry());
        assert!(app.tabs_held());
        let (available, width) = app.tab_strip_geometry();
        assert_eq!(
            app.chrome_ui.tabs_hold.get(),
            Some(&crate::interaction::hover_hold::HeldWidth::new(
                width,
                available,
                app.workspace.shown()
            ))
        );
    }

    #[test]
    fn the_tab_that_slides_under_the_pointer_is_hovered_in_the_closed_ones_place() {
        for held in [true, false] {
            let mut app = tab_fixture(5, 1100.0);
            let order: Vec<_> = app.workspace.shown().collect();
            if held {
                drop(app.update_chrome(Action::TabsHover(true)));
            }
            drop(app.update_chrome(Action::HoverTab(Some(order[1]))));
            let durable = Arc::make_mut(&mut app.durable);
            durable.cards.retain(|card| card.id != order[1]);
            app.workspace = Cagents::rebuild_workspace(&app.durable);
            app.workspace.resize_viewport(1100.0);
            drop(app.sync_chrome());
            // Held, the next tab's close button comes to rest under the
            // pointer and shows; otherwise the tabs resized and nothing in
            // particular is under it.
            assert_eq!(app.chrome_ui.hovered_tab, held.then_some(order[2]));
            // The pointer leaving the strip hovers nothing, whichever tab
            // its last report named.
            drop(app.update_chrome(Action::TabsHover(false)));
            assert_eq!(app.chrome_ui.hovered_tab, None);
        }
    }

    #[test]
    fn a_narrowed_strip_renews_its_hold_at_the_narrower_width() {
        let mut app = tab_fixture(5, 1600.0);
        drop(app.update_chrome(Action::TabsHover(true)));
        app.workspace.resize_viewport(900.0);
        drop(app.sync_chrome());
        let narrowed = app.live_tab_strip_geometry();
        assert_eq!(app.tab_strip_geometry(), narrowed);
        // The hold is renewed at the narrowed width: closing tabs keeps it,
        // and never brings back the width the wider strip had.
        while app.workspace.shown().count() > 1 {
            close_last_tab(&mut app);
            assert_eq!(app.tab_strip_geometry(), narrowed);
        }
        drop(app.update_chrome(Action::TabsHover(false)));
        assert_eq!(app.tab_strip_geometry(), app.live_tab_strip_geometry());
    }

    #[test]
    fn other_tabs_under_the_pointer_are_not_held_at_the_last_ones_width() {
        // Five compact tabs give way, under a pointer that stays, to two
        // others, as when another set of tabs is shown in their place.
        let mut app = tab_fixture(5, 1100.0);
        for card in app.durable.cards.iter() {
            app.chrome_ui
                .user_titles
                .insert(card.id, "A long conversation title".into());
        }
        drop(app.sync_chrome());
        drop(app.update_chrome(Action::TabsHover(true)));
        let durable = Arc::make_mut(&mut app.durable);
        let others: Vec<_> = (0..2)
            .map(|_| super::super::tests::terminal_card_state())
            .collect();
        durable.focused = others.first().map(|card| card.id);
        durable.cards = others.into();
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.workspace.resize_viewport(1100.0);
        drop(app.sync_chrome());
        assert_eq!(app.tab_strip_geometry(), app.live_tab_strip_geometry());
    }

    #[test]
    fn tab_density_fits_four_compact_and_real_titles_when_comfortable() {
        let app = tab_fixture(30, 900.0);
        let (available, width) = app.tab_strip_geometry();
        assert!(
            4.0 * (width + crate::tab_strip::SPACING) + 2.0 * crate::tab_strip::EDGE_INSET
                <= available + 0.1
        );
        let mut app = tab_fixture(2, 1600.0);
        let id = app.durable.cards[0].id;
        app.chrome_ui
            .user_titles
            .insert(id, "WWWWWWWWWWWWWWWWWWWW".into());
        app.workspace.resize_viewport(1600.0);
        drop(app.sync_chrome());
        let (_, width) = app.tab_strip_geometry();
        assert!(width >= measure_tab_title("WWWWWWWWWWWWWWWWWWWW") + 144.0);
        use iced::advanced::{
            Layout, layout,
            widget::{Operation, Tree},
        };
        struct TitleBounds(Option<iced::Rectangle>);
        impl Operation for TitleBounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
                if text == "WWWWWWWWWWWWWWWWWWWW" {
                    self.0 = Some(bounds);
                }
            }
        }
        let renderer = super::super::tests::headless_renderer();
        let mut header = app.column_header(id, true, width);
        let mut tree = Tree::new(header.as_widget());
        let size = iced::Size::new(width, design::PRIMARY_CONTROL_SIZE);
        let node =
            header
                .as_widget_mut()
                .layout(&mut tree, &renderer, &layout::Limits::new(size, size));
        let mut title = TitleBounds(None);
        header
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut title);
        assert!(
            title.0.expect("actual mounted title text").width
                >= measure_tab_title("WWWWWWWWWWWWWWWWWWWW"),
            "the real title allocation must fit, after its icon, padding and controls"
        );
    }

    #[test]
    fn tab_density_compacts_overflowing_rows_even_in_wide_workspaces() {
        for viewport in [900.0, 1500.0, 1600.0] {
            let mut app = tab_fixture(12, viewport);
            for card in app.durable.cards.iter() {
                app.chrome_ui
                    .user_titles
                    .insert(card.id, "A long conversation title".into());
            }
            drop(app.sync_chrome());
            let (available, width) = app.tab_strip_geometry();
            assert!(width < design::TAB_MIN_WIDTH, "{viewport}: compact tabs");
            let visible = ((available - 2.0 * crate::tab_strip::EDGE_INSET)
                / (width + crate::tab_strip::SPACING))
                .floor();
            assert!(visible >= if viewport >= 1500.0 { 9.0 } else { 4.0 });
            app.open_pane_inspector_now(app.workspace.focused().unwrap());
            assert_eq!(app.tab_strip_geometry(), (available, width));
        }
    }

    #[test]
    fn tabs_shrink_continuously_past_the_rows_fit_boundary() {
        let mut app = tab_fixture(2, 900.0);
        let (_, comfortable) = app.tab_strip_geometry();
        assert!(
            comfortable >= design::TAB_MIN_WIDTH,
            "few tabs fit below 1100 px"
        );
        let (available, _) = app.tab_strip_geometry();
        let overhead = app.workspace.viewport_width() - available;
        let fitting = overhead
            + 2.0 * (comfortable + crate::tab_strip::SPACING)
            + 2.0 * crate::tab_strip::EDGE_INSET;
        app.workspace.resize_viewport(fitting + 0.5);
        assert_eq!(app.tab_strip_geometry().1, comfortable);
        // Just short of fitting, the tabs give up a sliver rather than
        // collapsing to a compact width.
        app.workspace.resize_viewport(fitting - 0.5);
        let (available, width) = app.tab_strip_geometry();
        assert!(width < comfortable && width > comfortable - 1.0, "{width}");
        assert!(
            (2.0 * (width + crate::tab_strip::SPACING) + 2.0 * crate::tab_strip::EDGE_INSET
                - available)
                .abs()
                < 0.01
        );
    }

    #[test]
    fn a_wide_window_shares_its_strip_rather_than_leaving_it_empty() {
        // Seven tabs, one with a title long enough to want the widest tab,
        // in a window about 2,500 px wide: the user's report, where they
        // fell to 112 px and left most of the strip empty.
        let mut app = tab_fixture(7, 2_500.0);
        let first = app.durable.cards[0].id;
        app.chrome_ui.user_titles.insert(
            first,
            "codex-retry-the-workspace-snapshot-flake · cagents".into(),
        );
        drop(app.sync_chrome());
        let (available, width) = app.tab_strip_geometry();
        let row = 7.0 * (width + crate::tab_strip::SPACING) + 2.0 * crate::tab_strip::EDGE_INSET;
        assert!(width >= design::TAB_MIN_WIDTH, "{width}");
        assert!(
            (row - available).abs() < 0.01,
            "the row fills the strip ({row} of {available})"
        );
        // Every tab is wide enough for its title next to its mark and
        // controls, wherever the longest title had to give way.
        for card in &app.durable.cards {
            let chrome = &app.card_chrome[&card.id];
            if card.id != first {
                assert!(
                    chrome.title_width + TAB_CHROME_WIDTH <= width,
                    "{}",
                    chrome.title
                );
            }
        }
    }

    #[test]
    fn new_terminal_after_worktree_move_keeps_existing_numbers_distinct() {
        let mut app = tab_fixture(3, 1600.0);
        let moved = PathBuf::from("/moved-worktree");
        for card in &app.durable.cards {
            app.worktree_owners.insert(card.id, moved.clone());
        }
        let card = super::super::tests::terminal_card_state();
        let added = card.id;
        app.worktree_owners.insert(added, moved);
        Arc::make_mut(&mut app.durable).cards.insert(0, card);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.sync_chrome());
        assert!(app.card_chrome[&added].title.ends_with("(4)"));
    }

    #[test]
    fn new_terminal_after_scope_edit_uses_the_destination_counter() {
        let mut app = tab_fixture(6, 1600.0);
        let moved = app.durable.cards[2].id;
        assert_eq!(app.chrome_ui.terminal_ordinals[&moved], 3);

        let destination = PathBuf::from("/destination-worktree");
        let resident = super::super::tests::terminal_card_state();
        let resident_id = resident.id;
        let durable = Arc::make_mut(&mut app.durable);
        durable.card_scopes.insert(resident_id, destination.clone());
        durable.cards.push(resident);
        drop(app.sync_chrome());
        assert_eq!(app.chrome_ui.terminal_ordinals[&resident_id], 1);

        let cards_revision = app.durable.cards.revision();
        Arc::make_mut(&mut app.durable)
            .card_scopes
            .insert(moved, destination.clone());
        drop(app.sync_scoped_chrome(&[moved]));
        assert_eq!(app.durable.cards.revision(), cards_revision);

        let added = super::super::tests::terminal_card_state();
        let added_id = added.id;
        let durable = Arc::make_mut(&mut app.durable);
        durable.card_scopes.insert(added_id, destination.clone());
        durable.cards.insert(0, added);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.sync_scoped_chrome(&[added_id]));

        assert_eq!(app.chrome_ui.terminal_ordinals[&resident_id], 1);
        assert_eq!(app.chrome_ui.terminal_ordinals[&moved], 3);
        assert_eq!(app.chrome_ui.terminal_ordinals[&added_id], 4);
        assert_eq!(app.chrome_ui.terminal_next_ordinals[&destination], 4);
    }

    #[test]
    fn reported_terminal_titles_keep_osc_precedence_over_launch_fallbacks() {
        let mut app = tab_fixture(1, 1600.0);
        let id = app.durable.cards[0].id;
        if let CardKind::Terminal(session) = &mut Arc::make_mut(&mut app.durable).cards[0].kind {
            session.launch.working_directory = PathBuf::from("/repo/alpha");
        }
        for reported in ["alpha", "Terminal", "/repo/alpha"] {
            app.apply_reported_title(id, reported.into());
            drop(app.sync_chrome());
            assert_eq!(app.card_chrome[&id].title, reported);
            assert!(app.core.window.header_title.starts_with(reported));
        }
    }

    #[test]
    fn terminal_ordinals_survive_an_unrelated_tab_closing() {
        let mut app = tab_fixture(3, 1600.0);
        let survivor = app.durable.cards[2].id;
        let before = app.card_chrome[&survivor].title.clone();
        assert!(before.ends_with("(3)"), "{before}");
        assert_eq!(
            app.card_chrome[&survivor]
                .terminal_ordinal_suffix
                .as_deref(),
            Some(" (3)")
        );
        Arc::make_mut(&mut app.durable).cards.remove(0);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&survivor].title, before);
        assert_eq!(
            app.chrome_ui.terminal_ordinals.len(),
            2,
            "retired pane IDs must not accumulate in the ordinal cache"
        );
        let added = super::super::tests::terminal_card_state();
        let added_id = added.id;
        Arc::make_mut(&mut app.durable).cards.push(added);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.sync_chrome());
        assert!(
            app.card_chrome[&added_id].title.ends_with("(4)"),
            "retiring an ID must preserve the worktree's next ordinal"
        );
        assert_eq!(app.card_chrome[&survivor].title, before);
    }

    /// A terminal's number tells apart tabs titled alike, and only those:
    /// beside a title that already does, it reads as a count (#6770).
    #[test]
    fn only_terminals_titled_alike_show_their_numbers() {
        let mut app = tab_fixture(3, 1600.0);
        let ids: Vec<_> = app.durable.cards.iter().map(|card| card.id).collect();
        for id in &ids {
            assert!(app.card_chrome[id].terminal_ordinal_suffix.is_some());
        }
        // An agent names its tab; the shells beside it keep their numbers.
        app.apply_reported_title(ids[0], "agy · casmi".into());
        drop(app.sync_scoped_chrome(&[ids[0]]));
        assert_eq!(app.card_chrome[&ids[0]].title, "agy · casmi");
        assert_eq!(app.card_chrome[&ids[0]].terminal_ordinal_suffix, None);
        assert!(app.card_chrome[&ids[1]].title.ends_with(" (2)"));
        // Once no other tab shares its title, a shell's number goes too.
        app.apply_reported_title(ids[1], "Offline-mode cleanup".into());
        drop(app.sync_scoped_chrome(&[ids[1]]));
        for (id, title) in ids
            .iter()
            .zip(["agy · casmi", "Offline-mode cleanup", "Terminal"])
        {
            assert_eq!(app.card_chrome[id].title, title);
            assert_eq!(app.card_chrome[id].terminal_ordinal_suffix, None);
        }
        // Titled alike again, both show the numbers they always had, and
        // the scoped pass agrees with the full one.
        app.apply_reported_title(ids[1], "Terminal".into());
        drop(app.sync_scoped_chrome(&[ids[1]]));
        assert_eq!(app.card_chrome[&ids[1]].title, "Terminal (2)");
        assert_eq!(app.card_chrome[&ids[2]].title, "Terminal (3)");
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&ids[1]].title, "Terminal (2)");
        assert_eq!(app.card_chrome[&ids[2]].title, "Terminal (3)");
    }

    /// Shells in two directories of one checkout read alike where a row
    /// drops the directory ("fish"), so their tabs keep their numbers.
    #[test]
    fn shells_alike_beside_their_checkout_show_their_numbers() {
        let mut app = tab_fixture(2, 1600.0);
        let ids: Vec<_> = app.durable.cards.iter().map(|card| card.id).collect();
        let place = |app: &mut Cagents, id: CardId, directory: &str| {
            if let CardKind::Terminal(session) = &mut app.card_state_mut(id).unwrap().kind {
                session.launch.working_directory = PathBuf::from(directory);
            }
        };
        for (id, directory) in ids.iter().zip(["/repo/src", "/repo/docs"]) {
            Arc::make_mut(&mut app.durable)
                .card_scopes
                .insert(*id, PathBuf::from("/repo"));
            place(&mut app, *id, directory);
        }
        app.apply_reported_title(ids[0], "fish · src".into());
        app.apply_reported_title(ids[1], "fish · docs".into());
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&ids[0]].title, "fish · src (1)");
        assert_eq!(app.card_chrome[&ids[1]].title, "fish · docs (2)");
        // Elsewhere than the checkout, a row keeps the directory.
        place(&mut app, ids[1], "/elsewhere/docs");
        drop(app.sync_scoped_chrome(&[ids[1]]));
        assert_eq!(app.card_chrome[&ids[0]].title, "fish · src");
        assert_eq!(app.card_chrome[&ids[1]].title, "fish · docs");
    }

    #[test]
    fn closed_panes_wear_no_chrome_and_keep_their_numbers() {
        let mut app = tab_fixture(3, 1600.0);
        let closed = app.durable.cards[0].id;
        let survivor = app.durable.cards[2].id;
        let before = app.card_chrome[&survivor].title.clone();
        // A long-lived workspace holds many more closed cards than open ones.
        let history = (0..40)
            .map(|_| {
                let mut card = super::super::tests::terminal_card_state();
                card.existence = super::super::project_ui::removed_existence("history");
                card
            })
            .collect::<Vec<_>>();
        Arc::make_mut(&mut app.durable).cards.extend(history);
        app.card_state_mut(closed).unwrap().existence =
            super::super::project_ui::removed_existence("closed by the test");
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.shared_views.chrome_cards_visited.set(0);
        drop(app.sync_chrome());
        assert_eq!(
            app.shared_views.chrome_cards_visited.get(),
            2,
            "only the open panes are dressed"
        );
        assert_eq!(app.card_chrome.len(), 2);
        assert!(!app.card_chrome.contains_key(&closed));
        assert_eq!(app.card_chrome[&survivor].title, before);
        assert_eq!(app.chrome_ui.terminal_ordinals[&closed], 1);
        assert_eq!(app.chrome_ui.terminal_ordinals.len(), 43);
        let added = super::super::tests::terminal_card_state();
        let added_id = added.id;
        Arc::make_mut(&mut app.durable).cards.push(added);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.sync_chrome());
        assert!(
            app.card_chrome[&added_id].title.ends_with("(44)"),
            "closed terminals keep their numbers: {}",
            app.card_chrome[&added_id].title
        );
    }

    #[test]
    fn a_closed_card_the_strip_still_holds_keeps_its_chrome() {
        let mut app = tab_fixture(2, 1600.0);
        let card = app.durable.cards[1].id;
        app.card_state_mut(card).unwrap().existence =
            super::super::project_ui::removed_existence("closed by the test");
        // Still dressed, and still kept current, by both projection paths.
        app.chrome_ui.user_titles.insert(card, "Renamed".into());
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&card].title, "Renamed");
        app.chrome_ui
            .user_titles
            .insert(card, "Renamed again".into());
        drop(app.sync_scoped_chrome(&[card]));
        assert_eq!(app.card_chrome[&card].title, "Renamed again");
        // Once the strip lets it go, neither path dresses it.
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.sync_scoped_chrome(&[card]));
        assert!(!app.card_chrome.contains_key(&card));
        drop(app.sync_chrome());
        assert!(!app.card_chrome.contains_key(&card));
        assert_eq!(app.chrome_ui.terminal_ordinals[&card], 2);
    }

    /// A closed terminal has no chrome, so only the workspace changing
    /// releases its number when the card leaves it; the next terminal still
    /// counts on from the highest number given.
    #[test]
    fn a_closed_terminal_leaving_the_workspace_releases_its_number() {
        let mut app = tab_fixture(2, 1600.0);
        let mut history = super::super::tests::terminal_card_state();
        history.existence = super::super::project_ui::removed_existence("history");
        let history_id = history.id;
        Arc::make_mut(&mut app.durable).cards.push(history);
        drop(app.sync_chrome());
        assert_eq!(app.chrome_ui.terminal_ordinals[&history_id], 3);
        assert!(!app.card_chrome.contains_key(&history_id));
        let chrome = app.card_chrome.len();
        Arc::make_mut(&mut app.durable)
            .cards
            .retain(|card| card.id != history_id);
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome.len(), chrome);
        assert!(!app.chrome_ui.terminal_ordinals.contains_key(&history_id));
        let added = super::super::tests::terminal_card_state();
        let added_id = added.id;
        Arc::make_mut(&mut app.durable).cards.push(added);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        drop(app.sync_chrome());
        assert!(
            app.card_chrome[&added_id].title.ends_with("(4)"),
            "{}",
            app.card_chrome[&added_id].title
        );
    }
    use super::*;

    #[test]
    fn pane_menu_hints_follow_configured_focused_target_only() {
        use widget::menu::Action as _;
        let id = CardId::new();
        let mut shortcuts = crate::settings::KeyboardShortcuts {
            close_focused_column: vec!["Ctrl+Alt+F5".into()],
            ..crate::settings::KeyboardShortcuts::default()
        };
        let bindings = pane_menu_bindings(id, true, false, &shortcuts);
        let (key, action) = bindings
            .iter()
            .find(|(_, action)| matches!(action.1, PaneMenuCommand::Close))
            .unwrap();
        assert!(key.matches(
            keyboard::Modifiers::CTRL | keyboard::Modifiers::ALT,
            &keyboard::Key::Named(keyboard::key::Named::F5),
            None
        ));
        assert!(matches!(action.message(), Message::CloseCard(target) if target == id));
        assert!(pane_menu_bindings(id, false, false, &shortcuts).is_empty());
        shortcuts.close_focused_column.clear();
        assert!(
            !pane_menu_bindings(id, true, false, &shortcuts)
                .values()
                .any(|action| matches!(action.1, PaneMenuCommand::Close))
        );
    }

    /// Retain the actual Settings pane while rename and palette modals change.
    /// Apply runtime operations to every real control in this same tree.
    fn rename_fixture_view(app: &Cagents) -> Element<'_, Message> {
        widget::column::with_children(vec![
            app.card_view(app.workspace.focused().unwrap(), true, false),
            app.palette_surface()
                .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
            app.pane_rename_surface()
                .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
        ])
        .into()
    }

    fn rename_fixture_step(
        app: &Cagents,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        task: Task<Message>,
        type_text: bool,
    ) -> Vec<Message> {
        use iced::advanced::{Layout, Shell, clipboard, layout, mouse};
        use iced::{Event, Rectangle, Size, futures::StreamExt};

        let mut element = rename_fixture_view(app);
        tree.diff(element.as_widget_mut());
        let viewport = Rectangle::with_size(Size::new(1000.0, 1600.0));
        let node = element.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut messages = Vec::new();
        executor.block_on(async {
            if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                // Apply actual immediate runtime effects. Destination changes
                // also schedule maintenance timers; they are not the focus
                // contract and need not finish before typing into the widget.
                while let Ok(Some(action)) =
                    tokio::time::timeout(Duration::from_millis(250), stream.next()).await
                {
                    match action {
                        iced::runtime::Action::Widget(operation) => {
                            let mut next = Some(operation);
                            while let Some(mut operation) = next.take() {
                                element.as_widget_mut().operate(
                                    tree,
                                    Layout::new(&node),
                                    renderer,
                                    operation.as_mut(),
                                );
                                if let iced::advanced::widget::operation::Outcome::Chain(chained) =
                                    operation.finish()
                                {
                                    next = Some(chained);
                                }
                            }
                        }
                        iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                            messages.push(message);
                        }
                        iced::runtime::Action::Window(_) => {}
                        _ => panic!("unexpected runtime action in focus fixture"),
                    }
                }
            }
        });
        executor.shutdown_background();
        if type_text {
            element.as_widget_mut().update(
                tree,
                &Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Character("x".into()),
                    modified_key: keyboard::Key::Character("x".into()),
                    physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyX),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: Some("x".into()),
                    repeat: false,
                }),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        messages
    }

    fn rename_test_app() -> Cagents {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.cards.insert(card, CardRuntime::Settings);
        app.card_state_mut(card).unwrap().kind = CardKind::Settings;
        app
    }

    #[test]
    fn rename_dismissal_restores_retained_settings_input_and_preserves_title_policy() {
        use iced::advanced::widget::Tree;

        for dismissal in 0..3 {
            let mut app = rename_test_app();
            let card = app.workspace.focused().unwrap();
            let original = app.card_state(card).unwrap().title.clone();
            let renderer = super::super::tests::headless_renderer();
            let mut tree = Tree::new(rename_fixture_view(&app).as_widget());
            let focus = iced::widget::operation::focus(crate::settings_widgets::search_id())
                .map(cosmic::Action::App);
            let before = rename_fixture_step(&app, &mut tree, &renderer, focus, true);
            assert!(before.iter().any(|message| matches!(
                message, Message::SettingsSearchChanged(value) if value == "x"
            )));

            let open = app.update_chrome(Action::Rename(card));
            let during = rename_fixture_step(&app, &mut tree, &renderer, open, true);
            assert!(during.iter().any(|message| matches!(
                message, Message::ChromeUi(Action::RenameChanged(value)) if value == "x"
            )));
            assert!(
                !during
                    .iter()
                    .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
            );
            let _ = app.update_chrome(Action::RenameChanged(" New name ".into()));
            let close = match dismissal {
                0 => {
                    app.chrome_key_event(&keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(keyboard::key::Named::Escape),
                        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
                        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::empty(),
                        text: None,
                        repeat: false,
                    })
                    .expect("rename handles Escape")
                    .0
                }
                1 => app.update_chrome(Action::RenameCancel),
                _ => app.update_chrome(Action::RenameSubmit),
            };
            assert!(app.pane_rename_surface().is_none());
            assert_eq!(app.card_state(card).unwrap().title, original);
            assert_eq!(
                app.card_display_title(app.card_state(card).unwrap()),
                if dismissal == 2 {
                    "New name"
                } else {
                    &original
                }
            );
            let after = rename_fixture_step(&app, &mut tree, &renderer, close, true);
            assert!(after.iter().any(|message| matches!(
                message, Message::SettingsSearchChanged(value) if value == "x"
            )));
        }
    }

    #[test]
    fn channel_rename_submit_restores_the_current_settings_input() {
        use crate::model::{ChannelId, ChannelTitleSource, ProjectChannel};
        use iced::advanced::widget::Tree;

        let mut app = rename_test_app();
        let card = app.workspace.focused().unwrap();
        let channel = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                id: channel,
                project_id: crate::model::ProjectId::new(),
                title: "Old channel".into(),
                title_source: ChannelTitleSource::Prompt,
                ordinal: 0,
                shared: false,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(rename_fixture_view(&app).as_widget());
        let open = app.update_chrome(Action::RenameChannel(channel));
        let during = rename_fixture_step(&app, &mut tree, &renderer, open, true);
        assert!(during.iter().any(|message| matches!(
            message, Message::ChromeUi(Action::RenameChanged(value)) if value == "x"
        )));
        let _ = app.update_chrome(Action::RenameChanged(" New channel ".into()));
        let submit = app.update_chrome(Action::RenameSubmit);
        assert!(app.pane_rename_surface().is_none());
        assert_eq!(app.workspace.focused(), Some(card));
        let state = app
            .durable
            .channels
            .iter()
            .find(|state| state.id == channel)
            .unwrap();
        assert_eq!(state.title, "New channel");
        assert_eq!(state.title_source, ChannelTitleSource::Manual);
        let after = rename_fixture_step(&app, &mut tree, &renderer, submit, true);
        assert!(after.iter().any(|message| matches!(
            message, Message::SettingsSearchChanged(value) if value == "x"
        )));
    }

    #[test]
    fn blank_rename_submit_keeps_actual_input_focus() {
        use iced::advanced::widget::Tree;

        let mut app = rename_test_app();
        let card = app.workspace.focused().unwrap();
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(rename_fixture_view(&app).as_widget());
        let open = app.update_chrome(Action::Rename(card));
        let _ = rename_fixture_step(&app, &mut tree, &renderer, open, false);
        let _ = app.update_chrome(Action::RenameChanged(" ".into()));
        let submit = app.update_chrome(Action::RenameSubmit);
        assert!(app.pane_rename_surface().is_some());
        let after = rename_fixture_step(&app, &mut tree, &renderer, submit, true);
        assert!(after.iter().any(|message| matches!(
            message, Message::ChromeUi(Action::RenameChanged(value)) if value.ends_with('x')
        )));
        assert!(
            !after
                .iter()
                .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
        );
    }

    #[test]
    fn a_blank_channel_rename_clears_only_a_given_name() {
        use crate::model::{ChannelId, ChannelTitleSource, ProjectChannel, ProjectId};
        use crate::workspace_model::ModelEdit;
        let mut app = super::super::tests::context_inspector_test_app(true);
        let (tx, requests) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = tx;
        for (title, source, given) in [
            ("Roadmap", ChannelTitleSource::Manual, true),
            ("From its conversation", ChannelTitleSource::Provider, false),
            ("", ChannelTitleSource::Manual, false),
        ] {
            let id = ChannelId::new();
            Arc::make_mut(&mut app.durable).channels = vec![ProjectChannel {
                id,
                project_id: ProjectId::new(),
                title: title.into(),
                title_source: source,
                ordinal: 0,
                shared: true,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            }];
            if given {
                // Named in this window, and the registry has not answered.
                app.note_channel_retitle_queued(id, true);
            }
            assert_eq!(app.channel_is_named(id), given);
            drop(app.update_chrome(Action::RenameChannel(id)));
            // No conversation here names the channel, so the copy says what
            // clearing does without promising a name.
            let (placeholder, caption, submit) = app.channel_rename_copy(id, true);
            assert_eq!(placeholder, "Channel name");
            assert_eq!(
                caption,
                "The channel stays unnamed until its conversation names it."
            );
            assert_eq!(submit, given.then_some("Use automatic name"));
            assert_eq!(
                app.channel_rename_copy(id, false).1,
                if given {
                    "Clear the name to use its conversation's name."
                } else {
                    ""
                }
            );
            drop(app.update_chrome(Action::RenameChanged(" \t".into())));
            drop(app.update_chrome(Action::RenameSubmit));
            let sent = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
            if given {
                assert!(app.chrome_ui.rename.is_none());
                assert!(
                    matches!(sent.as_slice(), [ModelEdit::RetitleChannel { id: channel, title }]
                        if *channel == id && title.is_empty()),
                    "{sent:?}"
                );
                assert_eq!(app.durable.channels[0].title, "");
                assert!(!app.channel_is_named(id));
            } else {
                // Nothing to clear, so the draft stays open, as for a pane.
                assert!(app.chrome_ui.rename.is_some());
                assert!(sent.is_empty(), "{sent:?}");
                assert_eq!(app.durable.channels[0].title, title);
                assert_eq!(app.durable.channels[0].title_source, source);
                assert!(!app.channel_is_named(id));
                drop(app.update_chrome(Action::RenameCancel));
            }
        }
    }

    /// A channel only an agent named says so, keeps the agent's name when
    /// the person submits it unchanged, and takes the person's name over it.
    #[test]
    fn a_channel_an_agent_named_takes_the_persons_name_over_it() {
        use crate::model::{ChannelId, ChannelTitleSource, ProjectChannel, ProjectId};
        use crate::workspace_model::ModelEdit;
        let mut app = super::super::tests::context_inspector_test_app(true);
        let (tx, requests) = super::super::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = tx;
        let id = ChannelId::new();
        Arc::make_mut(&mut app.durable).channels = vec![ProjectChannel {
            id,
            project_id: ProjectId::new(),
            title: "Release".into(),
            title_source: ChannelTitleSource::Agent,
            ordinal: 0,
            shared: true,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        }];
        app.channel_ui.agent_names.insert(id, "Release".into());
        assert_eq!(
            app.channel_rename_copy(id, true),
            (
                "Release".into(),
                "Name cannot be blank. An agent named this channel; a name you give shows instead.",
                None
            )
        );
        assert_eq!(
            app.channel_rename_copy(id, false).1,
            "An agent named this channel. A name you give shows instead."
        );
        drop(app.update_chrome(Action::RenameChannel(id)));
        assert_eq!(app.chrome_ui.rename.as_ref().unwrap().1, "Release");
        drop(app.update_chrome(Action::RenameSubmit));
        assert!(app.chrome_ui.rename.is_none());
        assert!(
            requests.try_recv().is_err(),
            "the agent's name stays its own"
        );
        assert_eq!(
            app.durable.channels[0].title_source,
            ChannelTitleSource::Agent
        );

        drop(app.update_chrome(Action::RenameChannel(id)));
        drop(app.update_chrome(Action::RenameChanged("Shipping".into())));
        drop(app.update_chrome(Action::RenameSubmit));
        let sent = std::iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            matches!(sent.as_slice(), [ModelEdit::RetitleChannel { id: channel, title }]
                if *channel == id && title == "Shipping"),
            "{sent:?}"
        );
        assert_eq!(
            app.channel_rename_copy(id, true),
            (
                "Release".into(),
                "The channel takes the name an agent gave it.",
                Some("Use agent's name")
            )
        );
    }

    #[test]
    fn stale_rename_cancel_does_not_steal_focus_from_a_new_palette() {
        use iced::advanced::widget::Tree;

        let mut app = rename_test_app();
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(rename_fixture_view(&app).as_widget());
        let open = app.update_palette(palette_ui::Action::Open);
        let _ = rename_fixture_step(&app, &mut tree, &renderer, open, false);
        let late_cancel = app.update_chrome(Action::RenameCancel);
        let after = rename_fixture_step(&app, &mut tree, &renderer, late_cancel, true);
        assert!(after.iter().any(|message| matches!(
            message, Message::Palette(palette_ui::Action::Query(value)) if value == "x"
        )));
        assert!(
            !after
                .iter()
                .any(|message| matches!(message, Message::SettingsSearchChanged(_)))
        );
    }

    #[test]
    fn blank_pane_rename_keeps_the_draft_open_until_it_is_corrected() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let id = app.workspace.focused().unwrap();
        let original = app.card_state(id).unwrap().title.clone();
        for draft in ["", "   ", "\t\n"] {
            app.chrome_ui.rename = Some((RenameTarget::Pane(id), draft.into()));
            drop(app.update_chrome(Action::RenameSubmit));
            assert_eq!(app.chrome_ui.rename.as_ref().unwrap().1, draft);
            assert_eq!(app.card_state(id).unwrap().title, original);
        }
        app.chrome_ui.rename = Some((RenameTarget::Pane(id), original.clone()));
        drop(app.update_chrome(Action::RenameChanged(" New name ".into())));
        drop(app.update_chrome(Action::RenameSubmit));
        assert!(app.chrome_ui.rename.is_none());
        assert_eq!(
            app.card_display_title(app.card_state(id).unwrap()),
            "New name"
        );
        // The card keeps its own title under the name.
        assert_eq!(app.card_state(id).unwrap().title, original);
    }

    /// Clearing a pane's name gives it back its own title (#3085), as
    /// clearing a channel's gives it back its conversation's name.
    #[test]
    fn a_blank_pane_rename_clears_a_given_name() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let id = app.workspace.focused().unwrap();
        let own = app.card_state(id).unwrap().title.clone();
        drop(app.update_chrome(Action::Rename(id)));
        drop(app.update_chrome(Action::RenameChanged("Reviewer".into())));
        drop(app.update_chrome(Action::RenameSubmit));
        app.chrome_ui.published_titles.insert(id);

        drop(app.update_chrome(Action::Rename(id)));
        assert_eq!(app.chrome_ui.rename.as_ref().unwrap().1, "Reviewer");
        let (placeholder, caption, submit) = app.pane_rename_copy(id, false);
        assert_eq!(placeholder, own);
        assert_eq!(caption, "Clear the name to use the pane's automatic title.");
        assert_eq!(submit, Some("Rename"));
        let (placeholder, caption, submit) = app.pane_rename_copy(id, true);
        assert_eq!(placeholder, own);
        assert_eq!(caption, "The pane goes back to its automatic title.");
        assert_eq!(submit, Some("Use automatic name"));

        drop(app.update_chrome(Action::RenameChanged(" ".into())));
        drop(app.update_chrome(Action::RenameSubmit));
        assert!(app.chrome_ui.rename.is_none());
        assert!(!app.chrome_ui.user_titles.contains_key(&id));
        assert!(!app.chrome_ui.published_titles.contains(&id));
        assert_eq!(app.card_display_title(app.card_state(id).unwrap()), own);
        assert_eq!(app.capture_window_view().user_titles.get(&id), None);

        // With no name to clear, a blank draft does nothing.
        drop(app.update_chrome(Action::Rename(id)));
        assert_eq!(
            app.pane_rename_copy(id, true),
            (own.as_str().into(), "Name cannot be blank.", None)
        );
    }

    /// An agent's name shows under the person's: it titles a pane the
    /// person has not named, and clearing the person's name shows it again.
    #[test]
    fn an_agents_pane_name_shows_until_the_person_names_the_pane() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let id = app.workspace.focused().unwrap();
        app.chrome_ui.agent_names.insert(id, "Lead".into());
        assert_eq!(app.card_display_title(app.card_state(id).unwrap()), "Lead");
        // The person has no name to clear: the agent's is not theirs.
        assert_eq!(
            app.pane_rename_copy(id, true),
            (
                "Lead".into(),
                "Name cannot be blank. An agent named this pane; a name you give shows instead.",
                None
            )
        );
        assert_eq!(
            app.pane_rename_copy(id, false).1,
            "An agent named this pane. A name you give shows instead."
        );

        // Submitting the agent's name the field opened with keeps it the
        // agent's.
        drop(app.update_chrome(Action::Rename(id)));
        assert_eq!(app.chrome_ui.rename.as_ref().unwrap().1, "Lead");
        drop(app.update_chrome(Action::RenameSubmit));
        assert!(app.chrome_ui.rename.is_none());
        assert!(!app.chrome_ui.user_titles.contains_key(&id));

        drop(app.update_chrome(Action::Rename(id)));
        drop(app.update_chrome(Action::RenameChanged("Mine".into())));
        drop(app.update_chrome(Action::RenameSubmit));
        assert_eq!(app.card_display_title(app.card_state(id).unwrap()), "Mine");
        assert_eq!(
            app.pane_rename_copy(id, false),
            (
                "Lead".into(),
                "Clear the name to use the one an agent gave it.",
                Some("Rename")
            )
        );
        assert_eq!(
            app.pane_rename_copy(id, true),
            (
                "Lead".into(),
                "The pane takes the name an agent gave it.",
                Some("Use agent's name")
            )
        );

        drop(app.update_chrome(Action::Rename(id)));
        drop(app.update_chrome(Action::RenameChanged(String::new())));
        drop(app.update_chrome(Action::RenameSubmit));
        assert!(!app.chrome_ui.user_titles.contains_key(&id));
        assert_eq!(app.card_display_title(app.card_state(id).unwrap()), "Lead");
        // The agent's name is the registry's, which the window never saves.
        assert_eq!(app.capture_window_view().user_titles.get(&id), None);
    }

    /// A pane named before the card kept its own title took the name as its
    /// title; clearing it shows what such a pane starts with rather than the
    /// name again.
    #[test]
    fn a_name_the_card_also_took_is_forgotten_as_its_title_at_start() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        // The fixture's pane is a terminal.
        let id = app.workspace.focused().unwrap();
        app.card_state_mut(id).unwrap().title = "Old name".into();
        app.chrome_ui.user_titles.insert(id, "Old name".into());
        app.forget_names_taken_as_titles();
        assert_eq!(app.card_state(id).unwrap().title, "");
        assert_eq!(
            app.card_display_title(app.card_state(id).unwrap()),
            "Old name"
        );
        // Its runtime's titles keep its own title current beneath the name.
        assert!(app.apply_reported_title(id, "fish · src".into()));
        assert_eq!(
            app.card_display_title(app.card_state(id).unwrap()),
            "Old name"
        );
        assert_eq!(app.pane_rename_copy(id, true).0, "fish · src");
        app.chrome_ui.rename = Some((RenameTarget::Pane(id), String::new()));
        drop(app.update_chrome(Action::RenameSubmit));
        assert_eq!(
            app.card_display_title(app.card_state(id).unwrap()),
            "fish · src"
        );
        assert_eq!(untitled_card_title(&CardKind::Settings), "Settings");
    }

    #[test]
    fn sidebar_toggle_keeps_the_users_choice_across_window_resizes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        for width in [900.0, 1199.0, 1200.0, 1600.0] {
            let _ = app.resize_main_window(width, 900.0);
            assert_eq!(app.projects_sidebar_mode(), SidebarMode::Expanded);
            let _ = app.update_chrome(Action::ToggleProjects);
            assert_eq!(app.projects_sidebar_mode(), SidebarMode::Compact);
            let _ = app.resize_main_window(1600.0, 900.0);
            assert_eq!(app.projects_sidebar_mode(), SidebarMode::Compact);
            let _ = app.resize_main_window(width, 900.0);
            let _ = app.update_chrome(Action::ToggleProjects);
            assert_eq!(app.projects_sidebar_mode(), SidebarMode::Expanded);
        }
    }

    #[test]
    fn revealing_a_card_expands_the_sidebar() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let _ = app.resize_main_window(1000.0, 900.0);
        let _ = app.update_chrome(Action::ToggleProjects);
        assert_eq!(app.projects_sidebar_mode(), SidebarMode::Compact);
        let _ = app.update_chrome(Action::Reveal(card));
        assert_eq!(app.projects_sidebar_mode(), SidebarMode::Expanded);
        assert!(!app.workspace_inputs_blocked());
    }

    fn focus_main_window(app: &mut Cagents, focused: bool) {
        app.core
            .set_main_window_id(Some(cosmic::iced::window::Id::RESERVED));
        let _ = app.update(Message::RefreshUi(
            super::super::refresh_ui::Action::Focused(cosmic::iced::window::Id::RESERVED, focused),
        ));
        assert_eq!(app.refresh_ui.focused, focused);
    }

    /// The expiry timer runs only while a confirmation is waiting to retire
    /// and someone could be reading it: the window in the foreground and the
    /// notices closed. Time spent otherwise is added back to the deadline. It
    /// fires as a message that retires what is due.
    #[test]
    fn confirmations_retire_only_while_someone_could_read_them() {
        // A measurable pause, so a resume that shifted nothing cannot pass.
        let pause = || std::thread::sleep(Duration::from_millis(5));
        let mut app = super::super::tests::context_inspector_test_app(true);
        focus_main_window(&mut app, true);
        app.notices.record(TransientNotice::error("Still failing."));
        assert_eq!(
            app.notices.next_expiry(),
            None,
            "an idle window arms no timer"
        );
        let recorded = Instant::now();
        app.notices
            .record_at(TransientNotice::success("Account added."), recorded);
        let due = recorded + NOTICE_SUCCESS_LIFETIME;
        assert_eq!(app.notices.next_expiry(), Some(due));

        let _ = app.update(Message::ChromeUi(Action::ToggleNotices));
        assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
        assert_eq!(
            app.notices.next_expiry(),
            None,
            "nothing retires while read"
        );
        let paused = app.notices.paused_at.expect("reading pauses the countdown");
        // A timer that fired just before the popup opened changes nothing.
        let _ = app.update(Message::ExpireNotices);
        assert_eq!(app.notices.len(), 2);
        assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
        pause();
        let before = Instant::now();
        let _ = app.update(Message::ChromeUi(Action::Close));
        let after = Instant::now();
        let resumed = app.notices.next_expiry().expect("the countdown resumes");
        // Moved on by exactly the pause, which ended inside the update.
        assert!(
            due + (before - paused) <= resumed && resumed <= due + (after - paused),
            "the time spent reading is not counted"
        );

        focus_main_window(&mut app, false);
        assert_eq!(app.notices.next_expiry(), None, "nothing retires unseen");
        let paused = app.notices.paused_at.expect("the background pauses it");
        let _ = app.update(Message::ExpireNotices);
        assert_eq!(app.notices.len(), 2);
        pause();
        let before = Instant::now();
        focus_main_window(&mut app, true);
        let after = Instant::now();
        let refocused = app.notices.next_expiry().expect("focus resumes it");
        assert!(
            resumed + (before - paused) <= refocused && refocused <= resumed + (after - paused),
            "time in the background is not counted"
        );

        // Backdated, so the repeat is already due when the timer fires.
        app.notices.record_at(
            TransientNotice::success("Account added."),
            recorded - NOTICE_SUCCESS_LIFETIME,
        );
        let _ = app.update(Message::ExpireNotices);
        assert_eq!(app.notices.len(), 1);
        assert_eq!(app.notices.severity(), Some(NoticeSeverity::Error));
        assert_eq!(app.notices.next_expiry(), None);
    }

    /// The header's notices control, and the focused pane's inspector
    /// toggle below it, where the keyboard goes when the control does.
    /// The header's notices control. The focused pane's inspector toggle,
    /// where the keyboard goes when the control does, is mounted with the
    /// pane in [`notice_focus_fixture`].
    fn notice_header(app: &Cagents) -> Element<'_, Message> {
        widget::row::with_children(app.notice_control()).into()
    }

    fn notice_focus_fixture(app: &Cagents) -> Element<'_, Message> {
        widget::column::with_children(vec![
            notice_header(app),
            rename_fixture_view(app),
            app.dialog()
                .unwrap_or_else(|| widget::Space::new().width(1).height(1).into()),
        ])
        .into()
    }

    /// Mounts the header as `app` now draws it, then applies `task`'s widget
    /// operations to it, as the runtime does once an update has been drawn.
    /// Returns the messages the task produced and the ids holding focus after.
    fn apply_to_header(
        app: &Cagents,
        tree: &mut iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        task: Task<Message>,
    ) -> (Vec<Message>, Vec<String>) {
        use iced::advanced::widget::operation::{Focusable, Outcome};
        use iced::advanced::{Layout, layout, widget::Operation};
        use iced::{Rectangle, Size, futures::StreamExt};

        struct Focused(Vec<String>);
        impl Operation for Focused {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _: Rectangle,
                state: &mut dyn Focusable,
            ) {
                if let Some(id) = id
                    && state.is_focused()
                {
                    self.0.push(id.to_string());
                }
            }
        }

        let mut element = notice_focus_fixture(app);
        tree.diff(element.as_widget_mut());
        let node = element.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(1000.0, 1600.0)),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut messages = Vec::new();
        runtime.block_on(async {
            let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                return;
            };
            while let Ok(Some(action)) =
                tokio::time::timeout(Duration::from_millis(250), stream.next()).await
            {
                match action {
                    iced::runtime::Action::Widget(operation) => {
                        let mut next = Some(operation);
                        while let Some(mut operation) = next.take() {
                            element.as_widget_mut().operate(
                                tree,
                                Layout::new(&node),
                                renderer,
                                operation.as_mut(),
                            );
                            if let Outcome::Chain(chained) = operation.finish() {
                                next = Some(chained);
                            }
                        }
                    }
                    iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                        messages.push(message);
                    }
                    _ => {}
                }
            }
        });
        runtime.shutdown_background();
        let mut focused = Focused(Vec::new());
        element
            .as_widget_mut()
            .operate(tree, Layout::new(&node), renderer, &mut focused);
        (messages, focused.0)
    }

    /// The notices control goes with the last notice, whatever removes it.
    /// When it held the keyboard, the keyboard moves to the inspector toggle
    /// beside it rather than to nowhere; otherwise it stays where it is.
    #[test]
    fn the_last_notice_going_moves_the_keyboard_off_its_control() {
        let toggle = |app: &Cagents| {
            card_control_id(app.workspace.focused().unwrap(), "inspector.toggle").to_string()
        };
        let control = widget::Id::new(NOTICES_CONTROL_ID).to_string();
        // A confirmation retiring on its timer, and a failure withdrawn by
        // the reader giving up on what failed.
        let removals: [(&str, fn(&mut Cagents) -> Task<Message>); 2] = [
            ("timer", |app| {
                app.notices.record_at(
                    TransientNotice::success("Copied."),
                    Instant::now() - NOTICE_SUCCESS_LIFETIME,
                );
                app.update(Message::ExpireNotices)
            }),
            ("link cancel", |app| {
                let _ = app.update(Message::AccountUi(
                    super::super::account_ui::Action::LinkStart(crate::agent::Provider::Claude),
                ));
                let _ = app.update(Message::AccountUi(
                    super::super::account_ui::Action::LinkReady {
                        key: uuid::Uuid::new_v4(),
                        result: Err(crate::control::RequestError::Failed(
                            "no credentials there".into(),
                        )),
                    },
                ));
                app.update(Message::AccountUi(
                    super::super::account_ui::Action::LinkCancel,
                ))
            }),
        ];
        for (path, remove) in removals {
            for holds_keyboard in [true, false] {
                let mut app = super::super::tests::context_inspector_test_app(true);
                focus_main_window(&mut app, true);
                app.notices.record(TransientNotice::warning("Placeholder."));
                let renderer = super::super::tests::headless_renderer();
                let mut tree = iced::advanced::widget::Tree::new(notice_header(&app).as_widget());
                let target = if holds_keyboard {
                    widget::Id::new(NOTICES_CONTROL_ID)
                } else {
                    widget::Id::new("elsewhere")
                };
                let (_, focused) = apply_to_header(
                    &app,
                    &mut tree,
                    &renderer,
                    iced::widget::operation::focus(target),
                );
                assert_eq!(focused == [control.clone()], holds_keyboard, "{path}");
                app.notices.clear();

                let query = remove(&mut app);
                assert!(!app.has_chrome_notices(), "{path}");
                let (mut messages, _) = apply_to_header(&app, &mut tree, &renderer, query);
                assert!(
                    matches!(messages.as_slice(), [Message::NoticeControlRetired]),
                    "{path}: {messages:?}"
                );
                let moved = app.update(messages.pop().unwrap());
                assert!(app.notice_control().is_none(), "{path}");
                let (_, focused) = apply_to_header(&app, &mut tree, &renderer, moved);
                if holds_keyboard {
                    assert_eq!(focused, [toggle(&app)], "{path}");
                } else {
                    assert!(focused.is_empty(), "{path}: {focused:?}");
                }
            }
        }

        // A tree without the control answers nothing; the control still goes.
        let mut app = super::super::tests::context_inspector_test_app(true);
        focus_main_window(&mut app, true);
        app.notices.record_at(
            TransientNotice::success("Copied."),
            Instant::now() - NOTICE_SUCCESS_LIFETIME,
        );
        let query = app.update(Message::ExpireNotices);
        assert!(app.notice_control().is_some(), "kept for the query");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut messages = runtime.block_on(async {
            use cosmic::iced::futures::StreamExt;
            let mut messages = Vec::new();
            let mut stream = cosmic::iced::runtime::task::into_stream(query).unwrap();
            while let Some(action) = stream.next().await {
                match action {
                    cosmic::iced::runtime::Action::Widget(operation) => drop(operation),
                    cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                        messages.push(message);
                    }
                    _ => {}
                }
            }
            messages
        });
        assert!(
            matches!(messages.as_slice(), [Message::NoticeControlRetired]),
            "{messages:?}"
        );
        let _ = app.update(messages.pop().unwrap());
        assert!(app.notice_control().is_none());
    }

    #[test]
    fn retiring_notices_never_take_focus_from_a_newer_keyboard_owner() {
        use iced::advanced::widget::Tree;

        // Interleave both before the widget operation and after its reply:
        // neither a stale focus query nor its cleanup may override new UI.
        for before_operation in [false, true] {
            for owner in ["palette", "rename", "dialog", "editor"] {
                let mut app = rename_test_app();
                focus_main_window(&mut app, true);
                app.notices.record_at(
                    TransientNotice::success("Copied."),
                    Instant::now() - NOTICE_SUCCESS_LIFETIME,
                );
                let renderer = super::super::tests::headless_renderer();
                let mut tree = Tree::new(notice_focus_fixture(&app).as_widget());
                let (_, focused) = apply_to_header(
                    &app,
                    &mut tree,
                    &renderer,
                    iced::widget::operation::focus(widget::Id::new(NOTICES_CONTROL_ID)),
                );
                assert_eq!(focused, [NOTICES_CONTROL_ID.to_owned()]);
                let mut retirement = Some(app.update(Message::ExpireNotices));
                let mut replies = if before_operation {
                    Vec::new()
                } else {
                    apply_to_header(&app, &mut tree, &renderer, retirement.take().unwrap()).0
                };
                let (open, destination) = match owner {
                    "palette" => (
                        app.update_palette(palette_ui::Action::Open),
                        widget::Id::new("palette.query"),
                    ),
                    "rename" => (
                        app.update_chrome(Action::Rename(app.workspace.focused().unwrap())),
                        widget::Id::new(RENAME_INPUT),
                    ),
                    "dialog" => {
                        // Mount the real confirmation without requesting any
                        // daemon operation; Cancel is an actual dialog widget.
                        app.daemon_health_ui.confirmation = true;
                        let destination = widget::Id::new("daemon-health.cancel");
                        (
                            iced::widget::operation::focus(destination.clone()),
                            destination,
                        )
                    }
                    _ => {
                        let destination = crate::settings_widgets::search_id();
                        (
                            iced::widget::operation::focus(destination.clone()),
                            destination,
                        )
                    }
                };
                let (_, focused) = apply_to_header(&app, &mut tree, &renderer, open);
                assert_eq!(focused, [destination.to_string()], "{owner}");
                if let Some(retirement) = retirement {
                    replies = apply_to_header(&app, &mut tree, &renderer, retirement).0;
                }
                assert!(matches!(
                    replies.as_slice(),
                    [Message::NoticeControlRetired]
                ));
                let cleanup = app.update(replies.pop().unwrap());
                let (_, focused) = apply_to_header(&app, &mut tree, &renderer, cleanup);
                assert_eq!(
                    focused,
                    [destination.to_string()],
                    "{owner}, before operation: {before_operation}"
                );
            }
        }
    }

    #[test]
    fn a_new_notice_cancels_the_pending_focus_handoff() {
        use iced::advanced::widget::Tree;

        let mut app = rename_test_app();
        focus_main_window(&mut app, true);
        app.notices.record_at(
            TransientNotice::success("Copied."),
            Instant::now() - NOTICE_SUCCESS_LIFETIME,
        );
        let renderer = super::super::tests::headless_renderer();
        let mut tree = Tree::new(notice_focus_fixture(&app).as_widget());
        let _ = apply_to_header(
            &app,
            &mut tree,
            &renderer,
            iced::widget::operation::focus(widget::Id::new(NOTICES_CONTROL_ID)),
        );
        let retirement = app.update(Message::ExpireNotices);
        app.notices
            .record(TransientNotice::warning("A newer report."));
        let (mut replies, focused) = apply_to_header(&app, &mut tree, &renderer, retirement);
        assert_eq!(focused, [NOTICES_CONTROL_ID.to_owned()]);
        assert!(matches!(
            replies.as_slice(),
            [Message::NoticeControlRetired]
        ));
        let cleanup = app.update(replies.pop().unwrap());
        let (_, focused) = apply_to_header(&app, &mut tree, &renderer, cleanup);
        assert_eq!(focused, [NOTICES_CONTROL_ID.to_owned()]);
        assert_eq!(app.notices.len(), 1);
    }

    /// The pointer still rests on the Switch control, whose tooltip is open,
    /// when the notices popup opens from the header's other end.
    #[test]
    fn a_header_tooltip_does_not_hide_the_notices_popup() {
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use iced::advanced::widget::{Id, Operation};
        #[derive(Default)]
        struct Shown(Vec<Id>);
        impl Operation for Shown {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn container(&mut self, id: Option<&Id>, _: iced::Rectangle) {
                self.0.extend(id.cloned());
            }
        }
        let section = |id: &'static str| -> Element<'static, Message> {
            widget::popover(widget::text("anchor"))
                .popup(widget::container(widget::text(id)).id(Id::new(id)))
                .into()
        };
        let header: Element<'static, Message> = widget::header_bar()
            .start(section("tooltip"))
            .end(section("notices"))
            .into();
        let mut renderer = crate::app::tests::headless_renderer();
        let mut ui = UserInterface::build(
            header,
            iced::Size::new(800.0, 600.0),
            Cache::new(),
            &mut renderer,
        );
        let mut shown = Shown::default();
        ui.operate(&renderer, &mut shown);
        for id in ["tooltip", "notices"] {
            assert!(shown.0.contains(&Id::new(id)), "{id} is drawn");
        }
    }

    #[test]
    fn showing_a_switch_failure_keeps_its_explanation_open() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.notices
            .record(TransientNotice::error("Native attachment failed."));
        let _ = app.update_chrome(Action::ShowNoticesFor(card));
        assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
        let focus = app.chrome_ui.focus_index;
        let _ = app.update_chrome(Action::ShowNoticesFor(card));
        assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
        assert_eq!(app.chrome_ui.focus_index, focus);
        let _ = app.update_chrome(Action::Close);
        assert_eq!(app.chrome_ui.popup, None);
    }

    #[test]
    fn a_late_switch_failure_does_not_take_over_another_pane_or_dialog() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let source = app.workspace.focused().unwrap();
        app.notices
            .record(TransientNotice::error("Native attachment failed."));
        let next = super::super::tests::terminal_card_state();
        let destination = next.id;
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(next);
        durable.focused = Some(destination);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        let _ = app.update_chrome(Action::ShowNoticesFor(source));
        assert_eq!(app.chrome_ui.popup, None);
        assert_eq!(app.workspace.focused(), Some(destination));

        app.settings_reset_confirm = true;
        let _ = app.update_chrome(Action::ShowNoticesFor(destination));
        assert_eq!(app.chrome_ui.popup, None);
        assert!(app.settings_reset_confirm);
        app.settings_reset_confirm = false;
        let _ = app.update_chrome(Action::ToggleNewTab);
        let _ = app.update_chrome(Action::ShowNoticesFor(destination));
        assert_eq!(app.chrome_ui.popup, Some(Popup::NewTab));
    }

    #[test]
    fn restored_codex_status_is_an_icon_not_a_tab_or_window_name() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let id = app.workspace.focused().unwrap();
        for (title, expected) in [
            ("[ . ] Action Required | Fix parser", "Fix parser"),
            ("[ ! ] Action Required | Fix parser", "Fix parser"),
            ("[ ! ] Action Required", "Codex"),
        ] {
            let card = app.card_state_mut(id).unwrap();
            let CardKind::Terminal(session) = &mut card.kind else {
                unreachable!();
            };
            session.launch.program = "codex".into();
            card.title = title.into();
            drop(app.sync_chrome());
            assert_eq!(app.card_chrome[&id].title, expected);
            assert!(app.core.window.header_title.starts_with(expected));
        }
        let custom = "[ ! ] Action Required documentation";
        app.chrome_ui.user_titles.insert(id, custom.into());
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&id].title, custom);
        assert_eq!(app.core.window.header_title, custom);
    }

    #[test]
    fn tab_reaches_every_control_in_the_notices_popup() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.notices.record(TransientNotice::warning("first"));
        app.notices.record(TransientNotice::error("second"));
        let _ = app.update_chrome(Action::ToggleNotices);
        let ring = app.popup_focus_ring(Popup::Notices);
        let ids: Vec<String> = app
            .notices
            .recent()
            .map(|entry| notice_dismiss_id(entry.id))
            .collect();
        assert_eq!(
            ring,
            [
                NOTICES_DISMISS_ALL_ID,
                NOTICES_CLOSE_ID,
                ids[0].as_str(),
                ids[1].as_str()
            ]
        );
        // Opening lands on close, and Tab walks on to each notice's Dismiss.
        assert_eq!(ring[app.chrome_ui.focus_index], NOTICES_CLOSE_ID);
        let tab = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Tab),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Tab),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        };
        let mut visited = Vec::new();
        for _ in 0..ring.len() {
            assert!(app.chrome_key_event(&tab).is_some());
            visited.push(ring[app.chrome_ui.focus_index].clone());
        }
        assert_eq!(
            visited,
            [
                ids[0].as_str(),
                ids[1].as_str(),
                NOTICES_DISMISS_ALL_ID,
                NOTICES_CLOSE_ID
            ]
        );

        // Dismissing the last notice from the keyboard keeps focus in the
        // popup, on what took its place.
        app.chrome_ui.focus_index = 3;
        let last = app.notices.recent().last().unwrap().id;
        let _ = app.update(Message::DismissNotice(last));
        assert_eq!(app.chrome_ui.popup, Some(Popup::Notices));
        assert_eq!(app.chrome_ui.focus_index, 2);
    }

    /// The copy control of a command a notice ends with is in Tab's ring,
    /// after that notice's Dismiss (#4505).
    #[test]
    fn tab_reaches_the_copy_control_of_a_notice_command() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.notices.record(TransientNotice::warning(
            "box was reached over SSH, but its cagents daemon did not answer within 30 seconds. It may be busy or stuck: try again, or check it with `ssh box cagents daemon status`.",
        ));
        app.notices
            .record(TransientNotice::warning("`/srv/repo` is not a directory"));
        let _ = app.update_chrome(Action::ToggleNotices);
        // Newest first: the path, then the command.
        let ids: Vec<u64> = app.notices.recent().map(|entry| entry.id).collect();
        assert_eq!(
            app.popup_focus_ring(Popup::Notices),
            [
                NOTICES_DISMISS_ALL_ID.to_owned(),
                NOTICES_CLOSE_ID.to_owned(),
                notice_dismiss_id(ids[0]),
                notice_dismiss_id(ids[1]),
                notice_copy_id(ids[1]),
            ]
        );
    }

    #[test]
    fn an_open_popup_owns_tab_until_it_closes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.notices.record(TransientNotice::warning("first"));
        app.core.set_keyboard_nav(true);
        let _ = app.update(Message::ChromeUi(Action::ToggleNotices));
        // The shell's traversal would move focus a second time per Tab.
        assert!(!app.core.keyboard_nav());
        let _ = app.update(Message::ChromeUi(Action::Close));
        assert!(app.core.keyboard_nav());

        // A shell that had its traversal off keeps it off.
        app.core.set_keyboard_nav(false);
        let _ = app.update(Message::ChromeUi(Action::ToggleNewTab));
        let _ = app.update(Message::ChromeUi(Action::Close));
        assert!(!app.core.keyboard_nav());
    }

    #[test]
    fn terminal_find_native_enter_stays_with_the_focused_field_or_open_menu() {
        use cosmic::iced::{
            Event, Point, Size,
            advanced::{clipboard, widget::operation},
            event::Status,
            futures::StreamExt,
            mouse,
            runtime::{UserInterface, user_interface::Cache},
        };

        const WINDOW: Size = Size::new(600.0, 500.0);
        const ANCHOR: Point = Point::new(20.0, 16.0);

        #[derive(Default)]
        struct Clipboard(Vec<String>);

        impl iced::advanced::Clipboard for Clipboard {
            fn read_text(&self, _: clipboard::Kind, reply: Box<dyn FnOnce(Option<String>) + Send>) {
                reply(None);
            }

            fn write(&mut self, kind: clipboard::Kind, contents: String) {
                if matches!(kind, clipboard::Kind::Standard) {
                    self.0.push(contents);
                }
            }
        }

        struct Frames {
            cache: Cache,
            cursor: Point,
            find_bounds: Option<iced::Rectangle>,
            focused: Option<widget::Id>,
            clipboard: Clipboard,
        }

        impl Default for Frames {
            fn default() -> Self {
                Self {
                    cache: Cache::new(),
                    cursor: ANCHOR,
                    find_bounds: None,
                    focused: None,
                    clipboard: Clipboard::default(),
                }
            }
        }

        fn frame(
            app: &Cagents,
            card: CardId,
            renderer: &mut cosmic::Renderer,
            frames: &mut Frames,
            events: &[Event],
            task: Task<Message>,
        ) -> (Vec<Status>, Vec<Message>) {
            // Use the actual pane tab and terminal find strip. The native
            // runtime dispatches the menu overlay before its focused field.
            let content = widget::column::with_children(vec![
                app.column_header(card, true, WINDOW.width),
                app.terminal_find_view(card).unwrap(),
            ])
            .width(Length::Fill)
            .height(Length::Fill);
            let palette = app.palette_surface().map_or_else(
                || widget::Space::new().into(),
                |palette| {
                    crate::interaction::click_away(
                        widget::container(crate::interaction::opaque(palette))
                            .align_x(Alignment::Center)
                            .padding(2.0 * design::HEADER_HEIGHT)
                            .width(Length::Fill),
                        Some(Message::Palette(palette_ui::Action::Dismiss)),
                    )
                },
            );
            // As the window composes them: the keyboard stays with the
            // palette while it is open.
            let content = crate::interaction::focus_holding_layer(
                content.into(),
                palette,
                app.palette.is_open(),
            );
            let mut ui = UserInterface::build(
                content,
                WINDOW,
                std::mem::replace(&mut frames.cache, Cache::new()),
                renderer,
            );
            struct FindBounds {
                id: widget::Id,
                bounds: Option<iced::Rectangle>,
                focused: Option<widget::Id>,
            }
            impl iced::advanced::widget::Operation for FindBounds {
                fn traverse(
                    &mut self,
                    visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
                ) {
                    visit(self);
                }
                fn focusable(
                    &mut self,
                    id: Option<&widget::Id>,
                    bounds: iced::Rectangle,
                    state: &mut dyn operation::Focusable,
                ) {
                    if id == Some(&self.id) {
                        self.bounds = Some(bounds);
                    }
                    if state.is_focused() {
                        self.focused = id.cloned();
                    }
                }
            }
            let mut find = FindBounds {
                id: widget::Id::from(format!("terminal-find-{card}")),
                bounds: None,
                focused: None,
            };
            let mut messages = Vec::new();
            iced::futures::executor::block_on(async {
                if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                    while let Some(action) = stream.next().await {
                        match action {
                            iced::runtime::Action::Widget(mut operation) => loop {
                                ui.operate(renderer, operation.as_mut());
                                match operation.finish() {
                                    operation::Outcome::Chain(next) => operation = next,
                                    _ => break,
                                }
                            },
                            iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                                messages.push(message);
                            }
                            _ => panic!("unexpected runtime effect in native key fixture"),
                        }
                    }
                }
            });
            let cursor = mouse::Cursor::Available(frames.cursor);
            let (_, statuses) = ui.update(
                events,
                cursor,
                renderer,
                &mut frames.clipboard,
                &mut messages,
            );
            ui.operate(renderer, &mut find);
            frames.find_bounds = find.bounds;
            frames.focused = find.focused;
            frames.cache = ui.into_cache();
            (statuses, messages)
        }

        let key = |named, modifiers| keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(named),
            modified_key: keyboard::Key::Named(named),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        };
        enum Foreground {
            None,
            PaneMenu(usize),
            FindMenu,
            Palette,
        }
        let mut renderer = super::super::tests::headless_renderer();
        for (native_focus, remembered_focus, backwards, foreground) in [
            (false, false, false, Foreground::FindMenu),
            (false, false, false, Foreground::Palette),
            (true, true, false, Foreground::PaneMenu(3)),
            (true, true, false, Foreground::PaneMenu(1)),
            (true, false, false, Foreground::None),
            (true, false, true, Foreground::None),
            (true, true, false, Foreground::None),
            (true, true, true, Foreground::None),
            (false, true, false, Foreground::None),
        ] {
            let mut app = super::super::tests::context_inspector_test_app(true);
            app.pane_inspectors = pane_inspector::PaneInspectors::default();
            let card = app.workspace.focused().unwrap();
            let directory = tempfile::tempdir().unwrap();
            app.cards.insert(
                card,
                CardRuntime::Terminal(super::super::tests::unconnected_surface(
                    directory.path(),
                    TerminalId::new(),
                )),
            );
            drop(app.handle_terminal_find(terminal_ui::Action::Query(card, "needle".into())));
            let find = app.terminal_find.entry(card).or_default();
            find.open = true;
            find.focused = remembered_focus;
            find.matches = (0..3)
                .map(|row| crate::terminal::SearchMatch {
                    start_row: row,
                    start_column: 0,
                    end_row: row,
                    end_column: 6,
                })
                .collect::<Vec<_>>()
                .into();
            let mut frames = Frames::default();
            let focus = if native_focus {
                iced::widget::operation::focus(widget::Id::from(format!("terminal-find-{card}")))
                    .map(cosmic::Action::App)
            } else {
                Task::none()
            };
            let _ = frame(&app, card, &mut renderer, &mut frames, &[], focus);
            assert_eq!(
                app.terminal_find[&card].focused, remembered_focus,
                "programmatic native focus does not update the remembered flag"
            );
            let find_menu = matches!(foreground, Foreground::FindMenu);
            let palette = matches!(foreground, Foreground::Palette);
            let menu_steps = match foreground {
                Foreground::None | Foreground::Palette => 0,
                Foreground::PaneMenu(steps) => steps,
                Foreground::FindMenu => 2,
            };
            if palette {
                let open = app.update(Message::Palette(palette_ui::Action::Open));
                let query = app.update(Message::Palette(palette_ui::Action::Query(
                    "move pane left".into(),
                )));
                let (_, messages) = frame(
                    &app,
                    card,
                    &mut renderer,
                    &mut frames,
                    &[],
                    open.chain(query),
                );
                for message in messages {
                    drop(app.update(message));
                }
                assert!(app.palette.is_open());
                assert!(app.workspace_inputs_blocked());
                assert_eq!(frames.focused, Some(widget::Id::new("palette.query")));
                // The real palette floats below the exposed find field;
                // a click on that field only closes the palette, and the
                // field takes no keyboard from it.
                frames.cursor = frames.find_bounds.expect("native find field").center();
                for event in [
                    Event::Mouse(mouse::Event::CursorMoved {
                        position: frames.cursor,
                    }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ] {
                    let (_, messages) = frame(
                        &app,
                        card,
                        &mut renderer,
                        &mut frames,
                        &[event],
                        Task::none(),
                    );
                    for message in messages {
                        drop(app.update(message));
                    }
                }
                assert!(!app.palette.is_open(), "the click closes the palette");
                assert_ne!(
                    frames.focused,
                    Some(widget::Id::from(format!("terminal-find-{card}"))),
                    "the find field beneath took no focus"
                );
                assert!(
                    !app.terminal_find[&card].focused,
                    "the blocked find field keeps no focus"
                );
            }
            if find_menu {
                // Exercise the real text field's in-window context-menu
                // fallback. Native Wayland popup dispatch needs app evidence.
                frames.cursor = frames.find_bounds.expect("native find field").center();
                for event in [
                    Event::Mouse(mouse::Event::CursorMoved {
                        position: frames.cursor,
                    }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    Event::Keyboard(keyboard::Event::ModifiersChanged(
                        keyboard::Modifiers::COMMAND,
                    )),
                    Event::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Character("a".into()),
                        modified_key: keyboard::Key::Character("a".into()),
                        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyA),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::COMMAND,
                        text: None,
                        repeat: false,
                    }),
                    Event::Keyboard(keyboard::Event::ModifiersChanged(
                        keyboard::Modifiers::empty(),
                    )),
                ] {
                    let (statuses, messages) = frame(
                        &app,
                        card,
                        &mut renderer,
                        &mut frames,
                        std::slice::from_ref(&event),
                        Task::none(),
                    );
                    for message in messages {
                        drop(app.update(message));
                    }
                    if let Event::Keyboard(event) = event {
                        drop(app.update(Message::KeyEvent {
                            event,
                            captured: statuses == [Status::Captured],
                        }));
                    }
                }
                assert!(
                    app.terminal_find[&card].focused,
                    "ordinary click focused find"
                );
            }
            if menu_steps > 0 {
                for event in [
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                    Event::Window(iced::window::Event::RedrawRequested(Instant::now())),
                ] {
                    let (_, messages) = frame(
                        &app,
                        card,
                        &mut renderer,
                        &mut frames,
                        &[event],
                        Task::none(),
                    );
                    for message in messages {
                        drop(app.update(message));
                    }
                }
                for _ in 0..menu_steps {
                    let event = key(
                        keyboard::key::Named::ArrowDown,
                        keyboard::Modifiers::empty(),
                    );
                    let (statuses, messages) = frame(
                        &app,
                        card,
                        &mut renderer,
                        &mut frames,
                        &[Event::Keyboard(event.clone())],
                        Task::none(),
                    );
                    assert_eq!(statuses, [Status::Captured]);
                    assert!(messages.is_empty(), "menu navigation emits no find command");
                    drop(app.update(Message::KeyEvent {
                        event,
                        captured: true,
                    }));
                }
            }
            let event = key(
                keyboard::key::Named::Enter,
                if backwards {
                    keyboard::Modifiers::SHIFT
                } else {
                    keyboard::Modifiers::empty()
                },
            );
            let (statuses, messages) = frame(
                &app,
                card,
                &mut renderer,
                &mut frames,
                &[Event::Keyboard(event.clone())],
                Task::none(),
            );
            for message in messages.iter().cloned() {
                drop(app.update(message));
            }
            // Include the real subscription after widget messages. Copy path
            // checks menu isolation without Rename's modal shielding it.
            drop(app.update(Message::KeyEvent {
                event,
                captured: statuses == [Status::Captured],
            }));
            assert_eq!(
                app.terminal_find[&card].selected,
                if menu_steps > 0 || !native_focus {
                    0
                } else if backwards {
                    2
                } else {
                    1
                },
                "only the field with native focus may step, exactly once; \
                 widget messages: {messages:?}, clipboard writes: {:?}, statuses: {statuses:?}",
                frames.clipboard.0,
            );
            if find_menu {
                assert_eq!(statuses, [Status::Captured]);
                assert!(messages.is_empty(), "the text menu owns Enter");
                assert_eq!(frames.clipboard.0, ["needle"], "Copy runs exactly once");
                assert!(app.terminal_find[&card].focused);
            } else if palette {
                assert!(
                    !messages
                        .iter()
                        .any(|message| matches!(message, Message::TerminalFind(_))),
                    "the find field the press reached has no Enter to answer: {messages:?}"
                );
                // The click only closed the palette: it ran nothing, and
                // Enter after it runs nothing of the palette's either.
                assert!(!app.palette.is_open());
                assert_ne!(
                    app.settings.palette_recents.first().map(String::as_str),
                    Some("command:move_pane_left")
                );
                assert_eq!(app.workspace.focused(), Some(card));
                assert_eq!(app.workspace.order().collect::<Vec<_>>(), [card]);
            } else if menu_steps > 0 {
                assert_eq!(statuses, [Status::Captured]);
                assert_eq!(messages.len(), 1, "Enter activates only one menu action");
                assert!(matches!(
                    (&messages[0], menu_steps),
                    (Message::ChromeUi(Action::Rename(target)), 1)
                        | (Message::ChromeUi(Action::CopyPath(target)), 3) if *target == card
                ));
            } else if native_focus {
                assert_eq!(statuses, [Status::Captured]);
                assert_eq!(messages.len(), 1, "Enter emits one find command");
                assert!(matches!(
                    &messages[0],
                    Message::TerminalFind(terminal_ui::Action::Next(target, previous))
                        if *target == card && *previous == backwards
                ));
            } else {
                assert!(messages.is_empty(), "remembered focus cannot claim Enter");
            }
        }
    }

    #[test]
    fn terminal_activation_leaves_enter_for_the_input_surface() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use cosmic::iced::{Event, Rectangle, Size};

        let app = super::super::tests::context_inspector_test_app(true);
        let renderer = super::super::tests::headless_renderer();
        let card = app.workspace.focused().unwrap();
        assert!(matches!(
            app.card_state(card).unwrap().kind,
            CardKind::Terminal(_)
        ));
        for (target, title_activated) in [
            (workspace_widget::card_focus_id(card), false),
            (card_control_id(card, "title"), true),
        ] {
            let mut header = app.column_header(card, true, 320.0);
            let mut tree = Tree::new(header.as_widget());
            let viewport = Rectangle::with_size(Size::new(320.0, 40.0));
            let node = header.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            header.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut iced::advanced::widget::operation::focusable::focus::<()>(target),
            );
            let event = Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Enter),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            });
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            header.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            assert_eq!(shell.is_event_captured(), title_activated);
            drop(shell);
            assert_eq!(
                messages
                    .iter()
                    .any(|message| matches!(message, Message::FocusCard(id) if *id == card)),
                title_activated,
            );
        }
    }

    #[test]
    fn chat_column_title_does_not_adopt_the_terminal_focus_id() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, mouse, widget::Tree};
        use cosmic::iced::{Event, Rectangle, Size};

        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        let state = Arc::make_mut(&mut app.durable)
            .cards
            .iter_mut()
            .find(|state| state.id == card)
            .unwrap();
        let CardKind::Terminal(terminal) = &mut state.kind else {
            unreachable!();
        };
        terminal.launch.program = "codex".into();
        let session = chat_ui::conversion(terminal).expect("codex terminal converts");
        state.kind = CardKind::Chat(session);

        let renderer = super::super::tests::headless_renderer();
        for (target, title_activated) in [
            (workspace_widget::card_focus_id(card), false),
            (card_control_id(card, "title"), true),
        ] {
            let mut header = app.column_header(card, true, 320.0);
            let mut tree = Tree::new(header.as_widget());
            let viewport = Rectangle::with_size(Size::new(320.0, 40.0));
            let node = header.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            header.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut iced::advanced::widget::operation::focusable::focus::<()>(target.clone()),
            );
            let event = Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Enter),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            });
            let mut messages = Vec::new();
            let mut shell = Shell::new(&mut messages);
            header.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            assert_eq!(
                shell.is_event_captured(),
                title_activated,
                "focus target {target:?} should activate the title: {title_activated}"
            );
        }
    }

    /// Escape, a popup's Close control, or its own control again return
    /// the keyboard to the control that opened it; a press outside leaves
    /// the keyboard where the press put it.
    #[test]
    fn dismissing_a_header_popup_returns_to_its_control() {
        use crate::app::tests::task_focuses;
        let mut app = super::super::tests::context_inspector_test_app(false);
        for (open, popup, control) in [
            (Action::ToggleNewTab, Popup::NewTab, TOOLBAR_FOCUS_ID),
            (Action::ToggleNotices, Popup::Notices, NOTICES_CONTROL_ID),
            (
                Action::ToggleAttention,
                Popup::Attention,
                ATTENTION_CONTROL_ID,
            ),
        ] {
            let control = widget::Id::new(control);
            drop(app.update_chrome(open.clone()));
            assert_eq!(app.chrome_ui.popup, Some(popup));
            let Message::ChromeUi(dismiss) = popup.close().dismiss() else {
                unreachable!()
            };
            assert!(matches!(&dismiss, Action::Dismiss(to) if *to == control));
            let task = app.update_chrome(dismiss);
            assert_eq!(app.chrome_ui.popup, None);
            assert_eq!(task_focuses(task, &control), (true, false), "{popup:?}");

            drop(app.update_chrome(open.clone()));
            let task = app.update_chrome(open.clone());
            assert_eq!(app.chrome_ui.popup, None);
            assert_eq!(
                task_focuses(task, &control),
                (true, false),
                "{popup:?} toggled"
            );

            drop(app.update_chrome(open));
            let task = app.update_chrome(Action::Close);
            assert_eq!(app.chrome_ui.popup, None);
            assert_eq!(
                task_focuses(task, &control),
                (false, true),
                "{popup:?} outside"
            );
        }
    }
}

impl State {
    pub(super) fn with_user_titles(
        mut self,
        titles: HashMap<CardId, String>,
        published: HashSet<CardId>,
    ) -> Self {
        self.user_titles = titles.into();
        self.published_titles = published;
        self
    }
    pub(super) fn with_projects_collapsed(mut self, collapsed: bool) -> Self {
        self.projects_collapsed = collapsed;
        self
    }
    /// Whether a popup or a rename holds the keyboard. A popup that opened
    /// by itself doesn't.
    pub(super) fn is_open(&self) -> bool {
        (self.popup.is_some() && !self.popup_opened_itself) || self.rename.is_some()
    }

    /// Whether the open popup opened by itself and never took the keyboard.
    pub(super) fn popup_opened_itself(&self) -> bool {
        self.popup.is_some() && self.popup_opened_itself
    }

    /// The rename open now and its draft, if one is.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn rename_draft(&self) -> Option<&str> {
        self.rename.as_ref().map(|(_, draft)| draft.as_str())
    }

    /// The chrome popup open now, if one is.
    pub(super) fn open_popup(&self) -> Option<Popup> {
        self.popup
    }

    /// Whether a pane or channel is being renamed.
    pub(super) fn is_renaming(&self) -> bool {
        self.rename.is_some()
    }

    pub(super) fn close(&mut self) {
        self.popup = None;
        self.popup_opened_itself = false;
        self.notices_for = None;
    }

    /// Closes `popup` if it is the one open.
    pub(super) fn close_popup(&mut self, popup: Popup) {
        if self.popup == Some(popup) {
            self.close();
        }
    }

    /// Whether something other than pane `card` is being renamed: another
    /// pane or a channel. A click elsewhere does not end a rename.
    pub(super) fn renaming_other_than(&self, card: CardId) -> bool {
        self.rename
            .as_ref()
            .is_some_and(|(target, _)| *target != RenameTarget::Pane(card))
    }

    /// Drops a rename without applying it.
    pub(super) fn cancel_rename(&mut self) {
        self.rename = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Popup {
    NewTab,
    Notices,
    Attention,
    /// The waiting update's list of who it waits for.
    Update,
    /// The status bar's device chooser.
    Device,
    /// The status bar's phone pairing and connections.
    Phone,
    /// The status bar's usage and accounts for a provider, from its chip.
    Account(crate::agent::Provider),
}

impl Popup {
    /// The control that opens the popup, where Escape returns.
    pub(super) fn opener(self) -> widget::Id {
        widget::Id::new(match self {
            Self::NewTab => TOOLBAR_FOCUS_ID,
            Self::Notices => NOTICES_CONTROL_ID,
            Self::Attention => ATTENTION_CONTROL_ID,
            Self::Update => super::update_ui::WAITING_CONTROL_ID,
            Self::Device => super::device_ui::MENU_CONTROL_ID,
            Self::Phone => super::phone_ui::CONTROL_ID,
            Self::Account(provider) => return super::account_ui::chip_id(provider),
        })
    }

    /// The container the popup's controls are in, for a popup whose Tab
    /// walks whatever it draws rather than a ring of named controls.
    pub(super) fn focus_scope(self) -> Option<widget::Id> {
        match self {
            Self::NewTab | Self::Notices | Self::Attention | Self::Update => None,
            Self::Device => Some(widget::Id::new("device.menu.popover")),
            Self::Phone => Some(widget::Id::new("phone.popover")),
            Self::Account(provider) => Some(widget::Id::new(format!(
                "account.popover.{}",
                provider.executable()
            ))),
        }
    }

    /// Which side of its opener the popup opens on: above the status bar's
    /// controls, below the title bar's.
    pub(super) fn opens_above(self) -> bool {
        matches!(self, Self::Device | Self::Phone | Self::Account(_))
    }

    /// Whether the popup's body scrolls as a whole, in a
    /// [`crate::ui_controls::scrolling_popover`]'s frame.
    pub(super) fn scrolls(self) -> bool {
        matches!(self, Self::Phone | Self::Account(_))
    }

    /// How the popup closes: see [`crate::ui_controls::Close`]. An account
    /// popover's Escape first withdraws a question it asks.
    pub(super) fn close(self) -> crate::ui_controls::Close<Message> {
        let dismiss: fn(widget::Id) -> Message = match self {
            Self::Account(_) => {
                |opener| Message::AccountUi(super::account_ui::Action::Escape(opener))
            }
            _ => |opener| Message::ChromeUi(Action::Dismiss(opener)),
        };
        crate::ui_controls::Close::new(Message::ChromeUi(Action::Close), self.opener(), dismiss)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum NewTab {
    Terminal,
    Thread,
    Resume,
    Browser,
}

// Threads choose their model in the composer; backend details are automatic.
const NEW_TAB_CHOICES: [(&str, &str, NewTab, &str); 4] = [
    (
        "New thread",
        "Choose a model and start a conversation",
        NewTab::Thread,
        "chrome.new-tab.thread",
    ),
    (
        "Resume conversation",
        "Pick up an earlier conversation in this project or another",
        NewTab::Resume,
        "chrome.new-tab.resume",
    ),
    (
        "Terminal",
        "Shell in the current worktree",
        NewTab::Terminal,
        "chrome.new-tab.terminal",
    ),
    (
        "Browser",
        "Open a browser tab",
        NewTab::Browser,
        "chrome.new-tab.browser",
    ),
];

/// The new-tab menu's choices.
pub(super) fn new_tab_choices()
-> impl Iterator<Item = (&'static str, &'static str, NewTab, &'static str)> {
    NEW_TAB_CHOICES.into_iter()
}

#[derive(Debug, Clone)]
pub enum Action {
    HoverTab(Option<CardId>),
    /// The pointer left this tab. It ends that tab's hover only: moving onto
    /// a neighbour can deliver the neighbour's entry first.
    UnhoverTab(CardId),
    RenameChannel(crate::model::ChannelId),
    Rename(CardId),
    RenameChanged(String),
    RenameSubmit,
    RenameCancel,
    CloseOthers(CardId),
    CloseToRight(CardId),
    Clone(CardId),
    CopyPath(CardId),
    /// Copies a command a notice names.
    CopyCommand(String),
    Reveal(CardId),
    ToggleProjects,
    ToggleNewTab,
    ToggleNotices,
    MergedWorktreeNoticeVisible(u64),
    ToggleAttention,
    /// Opens or closes the waiting update's popover.
    ToggleUpdate,
    AttentionPage(usize),
    ShowNoticesFor(CardId),
    /// Closes the open popup, leaving the keyboard where it is: a press
    /// outside it, or something else taking its place.
    Close,
    /// Escape or a Close control closed the open popup: focus goes back to
    /// the control that opened it.
    Dismiss(widget::Id),
    TabsScrolled(f32),
    /// The header laid the strip out this wide.
    TabsMeasured(f32),
    /// The pointer came over the tab strip, or left it.
    TabsHover(bool),
    Launch(NewTab),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenameTarget {
    Pane(CardId),
    Channel(crate::model::ChannelId),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PaneMenuCommand {
    Rename,
    Clone,
    CopyPath,
    Reveal,
    CloseOthers,
    CloseToRight,
    Close,
    Switch,
    Fork(chat_ui::Target),
    ReviewChanges(chat_ui::Target),
    MoveTo(crate::model::ChannelId),
    MoveToChannel,
    MoveToAnotherProject,
    MoveBack(crate::model::ProjectId),
    OpenInChannel,
    RemoveFromWorkspace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PaneMenu(CardId, PaneMenuCommand);

/// What a card of `kind` is titled before its runtime names it: a chat's
/// provider default, nothing for a terminal, which then shows its command
/// and directory, and its kind for any other pane.
fn untitled_card_title(kind: &CardKind) -> &'static str {
    match kind {
        CardKind::Chat(session) => session.launch.provider.chat_title(),
        CardKind::Terminal(_) => "",
        kind => super::card_kind_labels(Some(kind)).type_label,
    }
}

// These shortcuts act on the focused pane. Do not advertise them on an
// unrelated tab's context menu as if they targeted that tab.
///
/// In the workspace, the close shortcut takes the pane's slot away.
fn pane_menu_bindings(
    id: CardId,
    focused: bool,
    workspace_slot: bool,
    shortcuts: &crate::settings::KeyboardShortcuts,
) -> HashMap<widget::menu::KeyBind, PaneMenu> {
    if !focused {
        return HashMap::new();
    }
    let close = if workspace_slot {
        PaneMenuCommand::RemoveFromWorkspace
    } else {
        PaneMenuCommand::Close
    };
    crate::interaction::menu_shortcuts([
        (
            shortcuts.rename_pane.as_slice(),
            PaneMenu(id, PaneMenuCommand::Rename),
        ),
        (
            shortcuts.clone_pane.as_slice(),
            PaneMenu(id, PaneMenuCommand::Clone),
        ),
        (
            shortcuts.close_focused_column.as_slice(),
            PaneMenu(id, close),
        ),
    ])
}

impl widget::menu::Action for PaneMenu {
    type Message = Message;
    fn message(&self) -> Message {
        let id = self.0;
        Message::ChromeUi(match self.1 {
            PaneMenuCommand::Rename => Action::Rename(id),
            PaneMenuCommand::Clone => Action::Clone(id),
            PaneMenuCommand::CopyPath => Action::CopyPath(id),
            PaneMenuCommand::Reveal => Action::Reveal(id),
            PaneMenuCommand::CloseOthers => Action::CloseOthers(id),
            PaneMenuCommand::CloseToRight => Action::CloseToRight(id),
            PaneMenuCommand::Close => return Message::CloseCard(id),
            PaneMenuCommand::OpenInChannel => {
                return Message::Slots(slots::Action::OpenInChannel(id));
            }
            PaneMenuCommand::RemoveFromWorkspace => {
                return Message::Slots(slots::Action::Remove(id));
            }
            PaneMenuCommand::Switch => return Message::ChatUi(chat_ui::Action::Switch(id)),
            PaneMenuCommand::Fork(target) => {
                return Message::ChatUi(chat_ui::Action::BranchPicker(target, true));
            }
            PaneMenuCommand::ReviewChanges(target) => {
                return Message::ChatUi(chat_ui::Action::ChangesPicker(target, true));
            }
            PaneMenuCommand::MoveTo(channel) => {
                return Message::MovePaneToChannel { card: id, channel };
            }
            PaneMenuCommand::MoveToChannel => {
                return Message::Palette(palette_ui::Action::MovePane(id));
            }
            PaneMenuCommand::MoveToAnotherProject => {
                return Message::Palette(palette_ui::Action::MovePaneElsewhere(id));
            }
            PaneMenuCommand::MoveBack(project) => {
                return Message::MovePaneBack { card: id, project };
            }
        })
    }
}

// Tabs retain a neutral keyboard focus cue without an accent outline.
fn column_title_style() -> cosmic::theme::Button {
    fn appearance(focused: bool, theme: &cosmic::Theme) -> widget::button::Style {
        widget::button::Style {
            border_radius: theme.cosmic().corner_radii.radius_s.into(),
            // The tab owns its selection surface. Keep its mark and title
            // inline rather than painting another button pill inside it.
            border_width: if focused { 1.0 } else { 0.0 },
            border_color: iced::Color::from(theme.current_container().on).scale_alpha(0.18),
            icon_color: Some(design::muted_icon_color(theme)),
            ..widget::button::Style::new()
        }
    }
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        disabled: Box::new(|_| widget::button::Style::new()),
        hovered: Box::new(appearance),
        pressed: Box::new(appearance),
    }
}

/// The focused pane's tab is the selected one. A hovered tab lifts by less,
/// so the tab under the pointer never reads as a second focused pane.
fn column_tab_style(
    theme: &cosmic::Theme,
    selected: bool,
    hovered: bool,
) -> iced::widget::container::Style {
    iced::widget::container::Style {
        background: if selected {
            Some(iced::Background::Color(crate::ui_controls::selected_fill(
                theme,
            )))
        } else if hovered {
            Some(iced::Background::Color(crate::ui_controls::hover_fill(
                theme,
            )))
        } else {
            None
        },
        border: iced::Border {
            radius: theme.cosmic().corner_radii.radius_s.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tab_style_tests {
    #[test]
    fn whole_tab_hover_is_visible_and_preserves_selection() {
        for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
            let style = |selected, hovered| super::column_tab_style(&theme, selected, hovered);
            assert!(style(false, false).background.is_none());
            assert!(style(false, true).background.is_some());
            assert_eq!(style(true, true).background, style(true, false).background);
            // The tab under the pointer must not look like the focused
            // pane's.
            assert_ne!(style(false, true).background, style(true, false).background);
        }
    }

    #[test]
    fn inline_tab_mark_and_title_do_not_paint_a_nested_hover_button() {
        let cosmic::theme::Button::Custom {
            active,
            hovered,
            pressed,
            ..
        } = super::column_title_style()
        else {
            unreachable!();
        };
        let theme = cosmic::Theme::dark();
        for appearance in [active, hovered, pressed] {
            assert!(appearance(false, &theme).background.is_none());
            let focused = appearance(true, &theme);
            assert!(focused.background.is_none());
            assert!(
                focused.border_width > 0.0,
                "keyboard focus retains a visible cue"
            );
        }
    }
}

const NOTICES_CONTROL_ID: &str = "chrome.notices";
/// The rename's field, and how wide the rename is drawn.
pub(super) const RENAME_INPUT: &str = "chrome.rename.input";
pub(super) const RENAME_WIDTH: f32 = 400.0;
const ATTENTION_CONTROL_ID: &str = "attention.control";
const RETIRING_NOTICES_ID: &str = "chrome.notices.retiring";
const NOTICES_CLOSE_ID: &str = "chrome.notices.close";
const NOTICES_DISMISS_ALL_ID: &str = "chrome.notices.dismiss";

/// Check ownership and transfer focus in one runtime operation chain. An
/// asynchronous boolean reply would become stale if another field, dialog or
/// popup took focus before the application handled it.
struct RetireNoticeFocus {
    source: widget::Id,
    marker: widget::Id,
    target: widget::Id,
    retiring: bool,
    focused: bool,
    target_present: bool,
}

impl iced::advanced::widget::Operation for RetireNoticeFocus {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation)) {
        visit(self);
    }

    fn container(&mut self, id: Option<&widget::Id>, _: iced::Rectangle) {
        self.retiring |= id == Some(&self.marker);
    }

    fn focusable(
        &mut self,
        id: Option<&widget::Id>,
        _: iced::Rectangle,
        state: &mut dyn iced::advanced::widget::operation::Focusable,
    ) {
        if id == Some(&self.source) {
            self.focused |= state.is_focused();
        }
        self.target_present |= id == Some(&self.target);
    }

    fn finish(&self) -> iced::advanced::widget::operation::Outcome<()> {
        use iced::advanced::widget::operation::{Outcome, focusable};
        if self.retiring && self.focused && self.target_present {
            // Iced applies chained operations synchronously, without an
            // intervening application message that could change the owner.
            Outcome::Chain(Box::new(focusable::focus(self.target.clone())))
        } else {
            Outcome::None
        }
    }
}

/// The deadline a notice expiry timer is armed for. As the subscription's
/// identity, an earlier deadline replaces the timer and an unchanged one
/// keeps it.
#[derive(Hash)]
struct NoticeExpiry(Instant);

fn notice_expiry_stream(
    expiry: &NoticeExpiry,
) -> impl cosmic::iced::futures::Stream<Item = Message> + use<> {
    let deadline = tokio::time::Instant::from_std(expiry.0);
    cosmic::iced::futures::stream::once(async move {
        tokio::time::sleep_until(deadline).await;
        Message::ExpireNotices
    })
}

fn notice_dismiss_id(id: u64) -> String {
    format!("chrome.notices.dismiss.{id}")
}

fn notice_retry_close_id(id: u64) -> String {
    format!("chrome.notices.retry-close.{id}")
}

fn notice_device_copy_id(id: u64, choice: &str) -> String {
    format!("chrome.notices.device-copy.{choice}.{id}")
}

fn notice_copy_id(id: u64) -> String {
    format!("chrome.notices.copy.{id}")
}

fn command<'a>(
    icon: impl Into<widget::icon::Handle>,
    label: impl Into<crate::interaction::TipBody<'a>>,
    id: widget::Id,
    action: Option<Message>,
) -> Element<'a, Message> {
    crate::ui_controls::icon_button(icon.into(), label)
        .on_press_maybe(action)
        .id(id)
        .into()
}

impl Cagents {
    fn dismiss_rename(&mut self) -> Task<Message> {
        if self.chrome_ui.rename.take().is_none() {
            return Task::none();
        }
        self.workspace
            .focused()
            .map_or_else(Task::none, |card| self.focus_pane_keyboard(card))
    }

    /// Keep Tab traversal and global shortcuts inside the open popup.
    /// Answers a key a rename or an open popup owns, with the projection
    /// the answer needs: typing into the rename and moving focus within a
    /// popup project nothing. `None` when neither owns the key.
    pub(super) fn chrome_key_event(
        &mut self,
        event: &keyboard::Event,
    ) -> Option<(Task<Message>, Projection)> {
        if self.chrome_ui.rename.is_some() {
            if is_escape_press(event) {
                return Some((self.update_chrome(Action::RenameCancel), Projection::Full));
            }
            return Some((Task::none(), Projection::Unchanged));
        }
        let popup = self.chrome_ui.popup?;
        if self.modal_is_open() {
            self.chrome_ui.close();
            return None;
        }
        // Its keys are still the reader's, wherever they were.
        if self.chrome_ui.popup_opened_itself {
            return None;
        }
        if is_escape_press(event) {
            let task = match popup {
                Popup::Account(_) => self.escape_account_popup(popup.opener()),
                _ => self.update_chrome(Action::Dismiss(popup.opener())),
            };
            return Some((task, Projection::Full));
        }
        let backwards = is_tab_press(event).or_else(|| match event {
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modifiers,
                ..
            } if popup == Popup::NewTab && modifiers.is_empty() => match key {
                keyboard::key::Named::ArrowUp => Some(true),
                keyboard::key::Named::ArrowDown => Some(false),
                _ => None,
            },
            _ => None,
        });
        if let Some(backwards) = backwards {
            if let Some(scope) = popup.focus_scope() {
                let step = if backwards {
                    crate::ui_controls::FocusStep::Previous
                } else {
                    crate::ui_controls::FocusStep::Next
                };
                return Some((
                    crate::ui_controls::focus_within(scope, step),
                    Projection::Unchanged,
                ));
            }
            let ring = self.popup_focus_ring(popup);
            let count = ring.len();
            self.chrome_ui.focus_index = if backwards {
                (self.chrome_ui.focus_index.min(count - 1) + count - 1) % count
            } else {
                (self.chrome_ui.focus_index + 1) % count
            };
            return Some((self.focus_popup_control(ring), Projection::Unchanged));
        }
        Some((Task::none(), Projection::Unchanged))
    }

    /// Every control the open popup draws, in the order it draws them, so
    /// Tab reaches each one - including a notice's own Dismiss and the
    /// update's Review - rather than a fixed subset. Never empty: the notices
    /// popup always has its close control.
    fn popup_focus_ring(&self, popup: Popup) -> Vec<Cow<'static, str>> {
        match popup {
            Popup::NewTab => new_tab_choices()
                .map(|(_, _, _, id)| Cow::Borrowed(id))
                .collect(),
            Popup::Attention => {
                let mut ring = vec![Cow::Borrowed("attention.close")];
                let notices = if self.attention_backend_current() {
                    self.attention_notices()
                } else {
                    Vec::new()
                };
                let page = self
                    .chrome_ui
                    .attention_page
                    .min(notices.len().saturating_sub(1) / 20);
                ring.extend(
                    notices
                        .iter()
                        .skip(page * 20)
                        .take(20)
                        .map(|notice| Cow::Owned(format!("attention.open.{}", notice.id))),
                );
                if page > 0 {
                    ring.push(Cow::Borrowed("attention.previous"));
                }
                if (page + 1) * 20 < notices.len() {
                    ring.push(Cow::Borrowed("attention.next"));
                }
                ring
            }
            Popup::Notices => {
                let mut ring = Vec::new();
                if !self.notices.is_empty() {
                    ring.push(Cow::Borrowed(NOTICES_DISMISS_ALL_ID));
                }
                ring.push(Cow::Borrowed(NOTICES_CLOSE_ID));
                // Each notice's Dismiss, then, under it, the copy control of
                // the command it ends with.
                for entry in self.notices.recent() {
                    ring.push(Cow::Owned(notice_dismiss_id(entry.id)));
                    if entry.worktree_close_retry().is_some() {
                        ring.push(Cow::Owned(notice_retry_close_id(entry.id)));
                    }
                    if let Some(NoticeKey::DeviceCopy(copy)) = entry.notice.key {
                        ring.extend(self.device_copy_choices(copy).into_iter().map(
                            |(_, _, _, choice)| Cow::Owned(notice_device_copy_id(entry.id, choice)),
                        ));
                    }
                    if super::command_text::trailing_command(&entry.notice.message).is_some() {
                        ring.push(Cow::Owned(notice_copy_id(entry.id)));
                    }
                }
                // In the order the notices draw them: the lane's own notice,
                // then the refused writes. Only one of them offers a retry.
                let health = self.save_health.as_ref();
                if health.is_some_and(|health| {
                    matches!(health.health, SessionSaveHealth::Recovered { .. })
                }) {
                    ring.push(Cow::Borrowed("session-save.acknowledge-recovery"));
                }
                if health.is_some_and(SaveHealthState::offers_retry) {
                    ring.push(Cow::Borrowed("session-save.retry"));
                }
                if self.refused_terminal_recovery_target().is_some() {
                    ring.push(Cow::Borrowed("session-recovery.open"));
                }
                if self.can_retry_view_seeds() {
                    ring.push(Cow::Borrowed(super::shared_views::seed_refusal::RETRY_ID));
                }
                ring
            }
            Popup::Update => self.waiting_focus_ring(),
            // Their Tab walks what they draw: see `Popup::focus_scope`.
            Popup::Device | Popup::Phone | Popup::Account(_) => Vec::new(),
        }
    }

    /// Whether the waiting update's popover is open.
    pub(super) fn update_popup_is_open(&self) -> bool {
        self.chrome_ui.popup == Some(Popup::Update)
    }

    /// Closes the waiting update's popover once the wait has ended, keeping
    /// the keyboard on the header rather than on a control that is gone.
    pub(super) fn reconcile_update_popup(&mut self) -> Task<Message> {
        if !self.update_popup_is_open() {
            return Task::none();
        }
        if self.modal_is_open() {
            // The dialog that opened over it takes the keyboard itself.
            self.chrome_ui.close();
        } else if self.idle_wait().is_none() {
            self.chrome_ui.close();
            return iced::widget::operation::focus(self.notice_focus_fallback())
                .map(cosmic::Action::App);
        }
        Task::none()
    }

    /// Focuses the control popup `popup`'s keyboard is on again, as once
    /// its surface has opened.
    #[cfg(feature = "integrated-browser")]
    pub(super) fn refocus_chrome_popup(&mut self, popup: Popup) -> Task<Message> {
        self.focus_chrome_popup(popup)
    }

    /// Puts the keyboard on the control popup `popup` is on, or opens on:
    /// the first one, for a popup whose Tab walks what it draws. A popup
    /// that opened by itself leaves the keyboard where it is.
    fn focus_chrome_popup(&mut self, popup: Popup) -> Task<Message> {
        if self.chrome_ui.popup_opened_itself {
            return Task::none();
        }
        if let Some(scope) = popup.focus_scope() {
            return crate::ui_controls::focus_within(scope, crate::ui_controls::FocusStep::First);
        }
        let ring = self.popup_focus_ring(popup);
        self.focus_popup_control(ring)
    }

    /// The control the open popup's keyboard is on.
    #[cfg(test)]
    pub(super) fn focused_popup_control(&self) -> Option<String> {
        let ring = self.popup_focus_ring(self.chrome_ui.popup?);
        ring.get(self.chrome_ui.focus_index)
            .map(|id| id.to_string())
    }

    /// Puts the keyboard on the choice `choice` of the notice about the
    /// device file copy `copy`, while the notices popup or the device
    /// dialog's banner shows it: a choice that replaced its notice took the
    /// control the keyboard was on.
    pub(super) fn focus_device_copy_choice(
        &mut self,
        copy: uuid::Uuid,
        choice: &str,
    ) -> Task<Message> {
        if self.device_ui.open {
            let id = super::device_copy::banner_choice_id(copy, choice);
            return iced::widget::operation::focus(widget::Id::new(id)).map(cosmic::Action::App);
        }
        if self.chrome_ui.popup != Some(Popup::Notices) {
            return Task::none();
        }
        let Some(entry) = self
            .notices
            .recent()
            .find(|entry| entry.notice.key == Some(NoticeKey::DeviceCopy(copy)))
        else {
            return Task::none();
        };
        let target = notice_device_copy_id(entry.id, choice);
        let ring = self.popup_focus_ring(Popup::Notices);
        let Some(index) = ring.iter().position(|id| *id == target) else {
            return Task::none();
        };
        self.chrome_ui.focus_index = index;
        self.focus_popup_control(ring)
    }

    /// Focuses the ring's control at `focus_index`, or its last one when the
    /// ring has shrunk under it.
    fn focus_popup_control(&mut self, ring: Vec<Cow<'static, str>>) -> Task<Message> {
        let Some(last) = ring.len().checked_sub(1) else {
            return Task::none();
        };
        self.chrome_ui.focus_index = self.chrome_ui.focus_index.min(last);
        let id = ring[self.chrome_ui.focus_index].clone();
        iced::widget::operation::focus(widget::Id::new(id)).map(cosmic::Action::App)
    }

    /// Gives an open popup sole ownership of Tab, and hands it back to the
    /// shell's traversal once the popup is gone or a dialog has taken over.
    pub(super) fn sync_popup_keyboard_nav(&mut self) {
        // Recording a shortcut owns every key, Tab included: the recorder
        // moves focus itself, or the key is the chord being recorded. The
        // palette's results answer Tab by stepping their selection.
        let owned = (self.chrome_ui.is_open()
            || self.chat_picker_owns_keyboard()
            || self.palette_owns_keyboard())
            && !self.modal_is_open();
        match (owned, self.chrome_ui.restore_keyboard_nav) {
            (true, None) => {
                self.chrome_ui.restore_keyboard_nav = Some(self.core.keyboard_nav());
                self.core.set_keyboard_nav(false);
            }
            (false, Some(restore)) => {
                self.chrome_ui.restore_keyboard_nav = None;
                // A close dialog that opened over the popup recorded the
                // popup's suppressed traversal as its own restore point, and
                // it owns Tab now: hand it the reader's real choice instead.
                if !self.adopt_terminal_close_keyboard_nav(restore)
                    && !self.adopt_chat_close_keyboard_nav(restore)
                    && !self.adopt_daemon_health_keyboard_nav(restore)
                    && !self.adopt_automation_approval_keyboard_nav(restore)
                    && !self.adopt_session_recovery_keyboard_nav(restore)
                    && !self.adopt_resume_keyboard_nav(restore)
                {
                    self.core.set_keyboard_nav(restore);
                }
            }
            _ => {}
        }
    }

    /// Keeps keyboard focus inside the notices popup after a notice leaves
    /// it, on the control that took the dismissed one's place.
    pub(super) fn refocus_notices(&mut self) -> Task<Message> {
        if self.chrome_ui.popup != Some(Popup::Notices) || self.modal_is_open() {
            return Task::none();
        }
        let ring = self.popup_focus_ring(Popup::Notices);
        self.focus_popup_control(ring)
    }

    /// The sidebar row that shows the focused pane `card`, made visible:
    /// the pane's own row wherever the list draws one - the Attention list,
    /// or a project whose checkouts are hidden - otherwise the row of the
    /// channel, checkout or folder the pane is in, revealed in the unfiltered
    /// list. A checkout whose row is hidden leaves its project's.
    pub(super) fn reveal_card_row(&mut self, card: CardId) -> Option<sidebar::SelectionRow> {
        // Unfold only the section that holds the row: a project or In
        // progress folded for other reasons stays as the user left it. A list
        // that draws no pane rows holds none.
        let pane = self
            .sidebar_state
            .attention_card_row(card)
            .map(sidebar::SelectionRow::Card);
        if let Some(row) = pane {
            match sidebar::pane_row_place(
                &self.sidebar_model,
                &self.sidebar_state,
                self.projects_sidebar_mode() == SidebarMode::Compact,
                row,
            ) {
                Some(sidebar::PaneRowPlace::Project(project)) => {
                    self.sidebar_state.expand_project(project);
                }
                Some(sidebar::PaneRowPlace::InProgress) => {
                    self.sidebar_state.unfold_in_progress();
                }
                None => {}
            }
            if self.visible_sidebar_rows().contains(&row) {
                return Some(row);
            }
        }
        let destination = self.active_workspace_destination()?;
        let (project, row) = self.sidebar_model.projects.iter().find_map(|project| {
            let row = match destination {
                WorkspaceDestination::Channel(id)
                    if project.channels.iter().any(|channel| channel.id == id) =>
                {
                    sidebar::SelectionRow::Channel(id)
                }
                WorkspaceDestination::Worktree(id)
                    if project.worktrees.iter().any(|worktree| worktree.id == id) =>
                {
                    sidebar::SelectionRow::Worktree(project.id, id)
                }
                WorkspaceDestination::Folder(id) if project.id == id => {
                    sidebar::SelectionRow::Project(id)
                }
                _ => return None,
            };
            Some((project.id, row))
        })?;
        self.sidebar_state.reveal_project(project);
        if let Some(pane) = pane
            && self.visible_sidebar_rows().contains(&pane)
        {
            return Some(pane);
        }
        Some(match row {
            sidebar::SelectionRow::Worktree(..)
                if !self
                    .sidebar_state
                    .worktree_display(project)
                    .shows_checkouts() =>
            {
                sidebar::SelectionRow::Project(project)
            }
            row => row,
        })
    }

    /// [`Self::update_chrome`] for the update loop, which also answers how
    /// much of the workspace projection the action changed. `None` leaves
    /// the update's own choice.
    ///
    /// The pointer crossing the tab strip hovers a tab and then none, twice
    /// per tab it passes. The hovered tab is drawn straight from this state,
    /// and no projection reads it.
    pub(super) fn update_chrome_ui(
        &mut self,
        action: Action,
    ) -> (Task<Message>, Option<Projection>) {
        // The strip's width is read only while drawing the tabs.
        let projection = matches!(
            action,
            Action::HoverTab(_) | Action::UnhoverTab(_) | Action::TabsMeasured(_)
        )
        .then_some(Projection::Unchanged);
        (self.update_chrome(action), projection)
    }

    /// Gives the keyboard to the rename field, if a rename is open.
    pub(super) fn focus_open_rename(&self) -> Option<Task<Message>> {
        self.chrome_ui.rename.as_ref().map(|_| {
            iced::widget::operation::focus(widget::Id::new(RENAME_INPUT)).map(cosmic::Action::App)
        })
    }

    pub(super) fn update_chrome(&mut self, action: Action) -> Task<Message> {
        // Ending a hover is never refused: a dialog that opens while a tab is
        // hovered would otherwise leave it drawn hovered once it closes. Nor
        // is the strip's width, which its sensor reports only once.
        if self.modal_is_open()
            && !matches!(
                action,
                Action::Close
                    | Action::Dismiss(_)
                    | Action::UnhoverTab(_)
                    | Action::TabsHover(_)
                    | Action::TabsMeasured(_)
            )
        {
            return Task::none();
        }
        if let Action::ShowNoticesFor(card) = &action
            && (self.workspace.focused() != Some(*card)
                || self
                    .chrome_ui
                    .popup
                    .is_some_and(|popup| popup != Popup::Notices))
        {
            return Task::none();
        }
        if matches!(action, Action::ToggleAttention | Action::AttentionPage(_))
            && self.focused_repository_is_saving()
        {
            return Task::none();
        }
        match action {
            Action::HoverTab(card) => {
                self.chrome_ui.hovered_tab = card;
                self.chrome_ui.hovered_slot =
                    card.and_then(|card| self.workspace.shown().position(|id| id == card));
                Task::none()
            }
            Action::UnhoverTab(card) => {
                if self.chrome_ui.hovered_tab == Some(card) {
                    self.chrome_ui.hovered_tab = None;
                }
                Task::none()
            }
            Action::RenameChannel(id) => {
                let Some(channel) = self
                    .durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == id)
                else {
                    return Task::none();
                };
                self.chrome_ui.rename = Some((RenameTarget::Channel(id), channel.title.clone()));
                iced::widget::operation::focus(widget::Id::new(RENAME_INPUT))
                    .chain(iced::widget::operation::select_all(widget::Id::new(
                        RENAME_INPUT,
                    )))
                    .map(cosmic::Action::App)
            }
            Action::Rename(id) => {
                let Some(card) = self.card_state(id) else {
                    return Task::none();
                };
                self.chrome_ui.rename = Some((
                    RenameTarget::Pane(id),
                    self.card_display_title(card).to_owned(),
                ));
                iced::widget::operation::focus(widget::Id::new(RENAME_INPUT))
                    .chain(iced::widget::operation::select_all(widget::Id::new(
                        RENAME_INPUT,
                    )))
                    .map(cosmic::Action::App)
            }
            Action::RenameChanged(value) => {
                if let Some((_, draft)) = &mut self.chrome_ui.rename {
                    *draft = value;
                }
                Task::none()
            }
            Action::RenameCancel => self.dismiss_rename(),
            Action::RenameSubmit => {
                if self.chrome_ui.rename.is_some() && self.refuse_workspace_write() {
                    return Task::none();
                }
                let Some((target, draft)) = self.chrome_ui.rename.as_ref() else {
                    return Task::none();
                };
                let target = *target;
                let Some(title) = normalize_card_name(draft) else {
                    return match target {
                        RenameTarget::Channel(id) if self.channel_has_given_name(id) => {
                            self.use_automatic_channel_name(id)
                        }
                        RenameTarget::Pane(id) if self.chrome_ui.user_titles.contains_key(&id) => {
                            self.use_automatic_pane_name(id)
                        }
                        RenameTarget::Channel(_) | RenameTarget::Pane(_) => Task::none(),
                    };
                };
                // The field opens with the agent's name; submitting it as it
                // was leaves the name the agent's to change, not the person's.
                let agents_unchanged = match target {
                    RenameTarget::Pane(id) => {
                        !self.chrome_ui.user_titles.contains_key(&id)
                            && self.chrome_ui.agent_names.get(&id) == Some(&title)
                    }
                    RenameTarget::Channel(id) => {
                        !self.channel_has_given_name(id)
                            && self.channel_ui.agent_names.get(&id) == Some(&title)
                    }
                };
                if agents_unchanged {
                    return self.dismiss_rename();
                }
                let restore = self.dismiss_rename();
                let id = match target {
                    RenameTarget::Pane(id) => id,
                    RenameTarget::Channel(id) => {
                        if let Some(channel) = Arc::make_mut(&mut self.durable)
                            .channels
                            .iter_mut()
                            .find(|channel| channel.id == id)
                        {
                            channel.title = title.clone();
                            channel.title_source = crate::model::ChannelTitleSource::Manual;
                        }
                        self.publish_model_edit(
                            crate::workspace_model::ModelEdit::RetitleChannel { id, title },
                        );
                        self.refresh_sidebar_channels();
                        self.persist();
                        return restore;
                    }
                };
                // The card keeps its own title, which clearing the name shows.
                self.chrome_ui.user_titles.insert(id, title.clone());
                let presentation = self
                    .card_state(id)
                    .map(|card| self.card_display_title(card).to_owned())
                    .unwrap_or(title);
                let _ = self.workspace.rename_card(id, presentation);
                self.refresh_attention_card_rows();
                self.persist();
                restore.chain(self.save_settings_task(false))
            }
            Action::CloseOthers(id) | Action::CloseToRight(id) => {
                let to_right = matches!(action, Action::CloseToRight(_));
                let order: Vec<_> = self.workspace.order().collect();
                let index = order
                    .iter()
                    .position(|candidate| *candidate == id)
                    .unwrap_or(order.len());
                self.chrome_ui.closing_group = order
                    .into_iter()
                    .enumerate()
                    .filter(|(position, candidate)| {
                        *candidate != id && (!to_right || *position > index)
                    })
                    .map(|(_, id)| id)
                    .collect();
                let dirty = self.chrome_ui.closing_group.iter().copied().filter(|id| matches!(self.cards.get(id), Some(CardRuntime::Repository(runtime)) if runtime.blocks_navigation())).collect();
                self.begin_dirty_close(DirtyCloseIntent::PaneGroup, dirty)
            }
            Action::Clone(id) => {
                let focus = self.dispatch(Message::FocusCard(id));
                if self.workspace.focused() == Some(id) {
                    Task::batch([focus, self.clone_focused_pane()])
                } else {
                    focus
                }
            }
            Action::CopyPath(id) => match self.cards.get(&id) {
                Some(CardRuntime::Repository(runtime)) => runtime
                    .selected_path()
                    .map(|path| runtime.descriptor.worktree.join(path))
                    .or_else(|| Some(runtime.descriptor.worktree.clone())),
                _ => self
                    .card_state(id)
                    .and_then(super::worktree_ui::card_directory)
                    .map(Path::to_path_buf),
            }
            .map_or_else(Task::none, |path| {
                chat_ui::invalidate_copy_intent();
                iced::clipboard::write(path.display().to_string())
            }),
            Action::CopyCommand(command) => {
                chat_ui::invalidate_copy_intent();
                iced::clipboard::write(command)
            }
            Action::Reveal(id) => {
                let was_collapsed = self.chrome_ui.projects_collapsed;
                self.chrome_ui.projects_collapsed = false;
                // A whole update rather than a dispatch: the row to reveal is
                // found in the sidebar as projecting the new focus leaves it.
                let focus = self.update(Message::FocusCard(id));
                if self.workspace.focused() != Some(id) {
                    self.chrome_ui.projects_collapsed = was_collapsed;
                    return focus;
                }
                self.synchronize_sidebar_selection();
                // Unfolding the sidebar to the row changes only the window's
                // view, which lives in its settings; the focus move saves
                // the workspace with the navigation burst.
                let reveal = self.reveal_card_row(id).map_or_else(Task::none, |row| {
                    sidebar::focus_and_reveal(sidebar::selection_row_focus_id(row))
                        .map(cosmic::Action::App)
                });
                Task::batch([focus, reveal, self.save_settings_task(false)])
            }
            // Whether the projects sidebar is folded belongs to the window's
            // view, saved with its settings, not to the workspace.
            Action::ToggleProjects => {
                self.chrome_ui.projects_collapsed = !self.chrome_ui.projects_collapsed;
                // The list is drawn afresh in its other form, which holds
                // rows of its own once the pointer is over it.
                self.sidebar_state.release_list_hold();
                self.save_settings_task(false)
            }
            Action::AttentionPage(page) => {
                if !self.attention_is_open() || !self.attention_backend_current() {
                    return Task::none();
                }
                self.chrome_ui.attention_page =
                    page.min(self.attention_notices().len().saturating_sub(1) / 20);
                self.chrome_ui.focus_index = 0;
                self.focus_popup_control(self.popup_focus_ring(Popup::Attention))
            }
            Action::MergedWorktreeNoticeVisible(id) => {
                if self.chrome_ui.popup == Some(Popup::Notices)
                    && self.refresh_ui.focused
                    && !self.modal_is_open()
                {
                    self.acknowledge_merged_worktree_notices(Some(id))
                } else {
                    Task::none()
                }
            }
            Action::ToggleNewTab
            | Action::ToggleNotices
            | Action::ToggleAttention
            | Action::ToggleUpdate
            | Action::ShowNoticesFor(_) => {
                let popup = if matches!(action, Action::ToggleNewTab) {
                    Popup::NewTab
                } else if matches!(action, Action::ToggleAttention) {
                    Popup::Attention
                } else if matches!(action, Action::ToggleUpdate) {
                    if self.idle_wait().is_none() {
                        return Task::none();
                    }
                    Popup::Update
                } else {
                    Popup::Notices
                };
                if self.chrome_ui.popup == Some(popup) {
                    if matches!(action, Action::ShowNoticesFor(_)) {
                        return Task::none();
                    }
                    // Its own control closes it, as Escape does.
                    return self.update_chrome(Action::Dismiss(popup.opener()));
                }
                // Notices shown for a pane return to the pane, where the
                // keyboard was.
                let notices_for = match action {
                    Action::ShowNoticesFor(card) => Some(card),
                    _ => None,
                };
                let task = self.open_chrome_popup(popup);
                if self.chrome_ui.popup == Some(popup) {
                    self.chrome_ui.notices_for = notices_for;
                }
                task
            }
            Action::Close => {
                self.chrome_ui.close();
                Task::none()
            }
            Action::Dismiss(opener) => {
                let opened_itself = self.chrome_ui.popup_opened_itself();
                let popup = self.chrome_ui.popup;
                let notices_for = self.chrome_ui.notices_for;
                self.chrome_ui.close();
                // It never took the keyboard, so has none to give back.
                if opened_itself {
                    return Task::none();
                }
                if popup.is_none()
                    || (popup == Some(Popup::Attention)
                        && (self.modal_is_open() || self.focused_repository_is_saving()))
                {
                    // A queued dismissal cannot unfocus a dialog/editor that
                    // acquired the keyboard after this overlay was drawn.
                    return Task::none();
                }
                match notices_for {
                    Some(card)
                        if popup == Some(Popup::Notices)
                            && self.workspace.shown().any(|shown| shown == card) =>
                    {
                        self.focus_pane_keyboard(card)
                    }
                    _ => crate::ui_controls::return_focus(opener).map(cosmic::Action::App),
                }
            }
            Action::Launch(kind) => {
                self.chrome_ui.close();
                match kind {
                    NewTab::Terminal => cosmic::task::message(Message::NewTerminal),
                    NewTab::Thread => self.new_native_thread(),
                    NewTab::Resume => self.update_resume(resume_ui::Action::Open),
                    NewTab::Browser => cosmic::task::message(Message::NewBrowser),
                }
            }
            Action::TabsScrolled(offset) => {
                self.chrome_ui.tabs_offset = offset;
                Task::none()
            }
            Action::TabsMeasured(width) => {
                if self
                    .chrome_ui
                    .tabs_strip_width
                    .is_none_or(|known| (known - width).abs() >= 0.5)
                {
                    self.chrome_ui.tabs_strip_width = Some(width);
                    self.refresh_tabs_hold();
                }
                Task::none()
            }
            Action::TabsHover(over) => {
                if !over {
                    self.chrome_ui.tabs_hold.release();
                    // Off the strip, no tab is under the pointer, whichever
                    // tab its last report named.
                    self.chrome_ui.hovered_tab = None;
                    self.chrome_ui.hovered_slot = None;
                } else if !self.tabs_held() {
                    // Taken on arrival, and afresh once the strip shows a
                    // tab the hold did not, at the width it made room at.
                    let (available, width) = self.live_tab_strip_geometry();
                    self.chrome_ui
                        .tabs_hold
                        .take(crate::interaction::hover_hold::HeldWidth::new(
                            width,
                            available,
                            self.workspace.shown(),
                        ));
                }
                Task::none()
            }
        }
    }

    fn new_tab_control(&self) -> Element<'_, Message> {
        let enabled = !self.modal_is_open();
        let control = command(
            Icon::Plus,
            crate::interaction::RichTip::new("New tab").rows(
                [
                    ("Thread", workspace_widget::GlobalShortcut::NewThread),
                    ("Terminal", workspace_widget::GlobalShortcut::NewTerminal),
                ]
                .into_iter()
                .filter_map(|(label, action)| {
                    workspace_widget::primary_shortcut(action, &self.settings.keyboard_shortcuts)
                        .map(|chord| crate::interaction::TipRow::shortcut(label, chord))
                }),
            ),
            widget::Id::new(TOOLBAR_FOCUS_ID),
            enabled.then_some(Message::ChromeUi(Action::ToggleNewTab)),
        );
        self.chrome_popover(
            Popup::NewTab,
            control,
            self.chrome_ui.popup == Some(Popup::NewTab) && enabled,
        )
    }

    /// `anchor` with chrome popup `popup` beside it while `open`: drawn as
    /// a surface of its own where the window system has them, so a browser
    /// page beside it stays in view, and in the window otherwise.
    pub(super) fn chrome_popover<'a>(
        &'a self,
        popup: Popup,
        anchor: impl Into<Element<'a, Message>>,
        open: bool,
    ) -> Element<'a, Message> {
        #[cfg(feature = "integrated-browser")]
        if super::chrome_popup::surfaces() {
            return crate::ui_controls::surface_popover(
                anchor,
                // A dialog's surface takes the popup's place while it is
                // open; the popup is placed again once it closes.
                (open && !self.window_layer_open()).then(|| {
                    Box::new(move |at| {
                        Message::ChromePopup(super::chrome_popup::Action::Placed(
                            super::chrome_popup::Shows::Popup(popup),
                            at,
                        ))
                    }) as Box<dyn Fn(iced::Rectangle) -> Message>
                }),
                popup.close(),
            );
        }
        let position = if popup.opens_above() {
            widget::popover::Position::Top
        } else {
            widget::popover::Position::Bottom
        };
        let content = open.then(|| self.chrome_popup_content(popup));
        if popup.scrolls() {
            crate::ui_controls::scrolling_popover(
                anchor,
                content,
                position,
                self.popup_close(popup),
            )
        } else {
            crate::ui_controls::popover(anchor, content, position, self.popup_close(popup))
        }
    }

    /// How popup `popup` closes: see [`Popup::close`]. One that opened by
    /// itself answers Escape only from inside, as it never took the
    /// keyboard: the key is still for wherever the reader is, such as a
    /// terminal.
    pub(super) fn popup_close(&self, popup: Popup) -> crate::ui_controls::Close<Message> {
        let close = popup.close();
        if self.chrome_ui.popup == Some(popup) && self.chrome_ui.popup_opened_itself {
            close.only_from_inside()
        } else {
            close
        }
    }

    /// Opens chrome popup `popup` in place of any other, with the keyboard
    /// on the control it opens on.
    pub(super) fn open_chrome_popup(&mut self, popup: Popup) -> Task<Message> {
        // The palette or a rename in a surface of its own holds the one
        // popup surface and the keyboard, which stays in it.
        #[cfg(feature = "integrated-browser")]
        if self.window_overlay_holds_surface() {
            return self.refocus_window_overlay();
        }
        // One that opened by itself becomes the reader's, keyboard and all.
        let adopted = self.chrome_ui.popup == Some(popup) && self.chrome_ui.popup_opened_itself;
        self.chrome_ui.close();
        if popup == Popup::Attention {
            self.chrome_ui.attention_page = 0;
        }
        self.chrome_ui.popup = Some(popup);
        #[cfg(feature = "integrated-browser")]
        let adopted = if adopted {
            self.adopt_chrome_popup_surface(popup)
        } else {
            Task::none()
        };
        #[cfg(not(feature = "integrated-browser"))]
        let _ = adopted;
        // The notices popup opens on its close control, which is not the
        // first stop when "Dismiss all" precedes it.
        let ring = self.popup_focus_ring(popup);
        self.chrome_ui.focus_index = match popup {
            Popup::NewTab | Popup::Attention | Popup::Device | Popup::Phone | Popup::Account(_) => {
                0
            }
            Popup::Notices => ring
                .iter()
                .position(|id| id == NOTICES_CLOSE_ID)
                .unwrap_or_default(),
            // Opens on its way forward; Enter would only review it.
            Popup::Update => ring
                .iter()
                .position(|id| id == super::update_ui::WAITING_NOW_ID)
                .unwrap_or_default(),
        };
        let focus = self.focus_chrome_popup(popup);
        #[cfg(feature = "integrated-browser")]
        let focus = adopted.chain(focus);
        focus
    }

    /// Opens chrome popup `popup` by itself, for something that arrived
    /// rather than for the reader's asking, leaving the keyboard where it
    /// is: only while no other popup, overlay or dialog is open, which the
    /// reader is in.
    pub(super) fn open_chrome_popup_by_itself(&mut self, popup: Popup) -> bool {
        if self.chrome_ui.popup.is_some()
            || self.chrome_ui.is_open()
            || self.modal_is_open()
            || self.chat_picker_is_open()
        {
            return false;
        }
        #[cfg(feature = "integrated-browser")]
        if self.window_overlay_holds_surface() {
            return false;
        }
        if self.palette.is_open() {
            return false;
        }
        self.chrome_ui.popup = Some(popup);
        self.chrome_ui.popup_opened_itself = true;
        self.chrome_ui.focus_index = 0;
        true
    }

    /// What chrome popup `popup` shows.
    pub(super) fn chrome_popup_content(&self, popup: Popup) -> Element<'_, Message> {
        match popup {
            Popup::NewTab => self.new_tab_menu(),
            Popup::Attention => self.attention_journal(),
            Popup::Notices => self.notices_list(),
            Popup::Update => self.idle_wait().map_or_else(
                || iced::widget::Space::new().into(),
                |wait| self.waiting_popover(&wait),
            ),
            Popup::Device => widget::container(self.device_popover())
                .id(Popup::Device
                    .focus_scope()
                    .expect("the device chooser has a scope"))
                .into(),
            Popup::Phone => widget::container(self.phone_popover_body())
                .id(Popup::Phone
                    .focus_scope()
                    .expect("the phone popover has a scope"))
                .into(),
            Popup::Account(provider) => widget::container(
                self.account_popover_content(provider)
                    .unwrap_or_else(|| iced::widget::Space::new().into()),
            )
            .id(popup.focus_scope().expect("an account popover has a scope"))
            .into(),
        }
    }

    /// The new-tab menu's content: a heading and a row for each kind of tab.
    pub(super) fn new_tab_menu(&self) -> Element<'_, Message> {
        let items = new_tab_choices().map(|(label, description, kind, id)| {
            let icon = match kind {
                NewTab::Terminal => Icon::Terminal.handle(),
                NewTab::Thread | NewTab::Resume => Icon::Chat.handle(),
                NewTab::Browser => Icon::Browser.handle(),
            };
            let tooltip: crate::interaction::TipBody<'_> = match kind {
                NewTab::Thread => workspace_widget::shortcut_tooltip(
                    workspace_widget::GlobalShortcut::NewThread,
                    &self.settings.keyboard_shortcuts,
                )
                .into(),
                NewTab::Terminal => workspace_widget::shortcut_tooltip(
                    workspace_widget::GlobalShortcut::NewTerminal,
                    &self.settings.keyboard_shortcuts,
                )
                .into(),
                NewTab::Browser | NewTab::Resume => description.into(),
            };
            crate::interaction::tooltip(
                crate::ui_controls::popover_item(
                    icon,
                    label,
                    description,
                    Message::ChromeUi(Action::Launch(kind)),
                )
                .id(widget::Id::new(id))
                .name(format!("New {label} tab")),
                tooltip,
            )
        });
        widget::column::with_children(vec![
            // On the items' icon column.
            widget::container(design::heading("New tab"))
                .padding([space::XS + space::XXS, space::S])
                .into(),
            crate::design::horizontal_rule(),
            widget::column::with_children(items)
                .spacing(space::XXS)
                .into(),
        ])
        .spacing(space::XS + space::XXS)
        .width(design::COMMAND_POPOVER_WIDTH)
        .into()
    }

    fn has_chrome_notices(&self) -> bool {
        !self.notices.is_empty()
            || self.has_terminal_save_notices()
            || self.has_close_failure_notices()
            || self.has_parked_stop_notices()
            || self.has_refused_view_seeds()
            || self
                .save_health
                .as_ref()
                .is_some_and(SaveHealthState::is_visible)
    }

    /// Wakes the shell when the earliest confirmation is due to retire, and
    /// never otherwise: with nothing waiting to retire, or the countdown
    /// paused, there is no timer.
    pub(super) fn notice_expiry_subscription(&self) -> Subscription<Message> {
        self.notices
            .next_expiry()
            .map_or_else(Subscription::none, |deadline| {
                Subscription::run_with(NoticeExpiry(deadline), notice_expiry_stream)
            })
    }

    /// Confirmations count down only while someone could be reading them as
    /// they appear: with the main window in the foreground and the notices
    /// closed. While the notices are open nothing retires, so an entry does
    /// not vanish from under the pointer or the keyboard; and a confirmation
    /// raised behind another window is still there when the user returns.
    /// Either way the countdown carries on from where it stopped.
    pub(super) fn sync_notice_countdown(&mut self) {
        let now = Instant::now();
        if self.refresh_ui.focused && self.chrome_ui.popup != Some(Popup::Notices) {
            self.notices.resume(now);
        } else {
            self.notices.pause(now);
        }
    }

    /// The notices control goes with the last notice, whatever removed it:
    /// a confirmation retiring, a dismissal, a success resolving a failure,
    /// a pane closing. Holding the keyboard, it would take the keyboard with
    /// it. So it stays until the widget operation conditionally hands focus
    /// to the inspector toggle beside it. The cleanup reply never moves focus.
    /// `before` is the control's severity before this update, if it showed.
    ///
    /// With the notices open, `reconcile_notice_popup` closes them and moves
    /// focus the same way.
    pub(super) fn retire_notice_control(
        &mut self,
        before: Option<NoticeSeverity>,
    ) -> Task<Message> {
        let Some(severity) = before else {
            return Task::none();
        };
        if self.has_chrome_notices()
            || self.chrome_ui.popup == Some(Popup::Notices)
            || self.chrome_ui.retiring_notice_control.is_some()
        {
            return Task::none();
        }
        self.chrome_ui.retiring_notice_control = Some(severity);
        // Collect even an empty operation outcome so an absent control still
        // retires. Focus is settled in the widget tree, never by this reply.
        iced::runtime::task::widget(RetireNoticeFocus {
            source: widget::Id::new(NOTICES_CONTROL_ID),
            marker: widget::Id::new(RETIRING_NOTICES_ID),
            target: self.notice_focus_fallback(),
            retiring: false,
            focused: false,
            target_present: false,
        })
        .collect()
        .map(|_| cosmic::Action::App(Message::NoticeControlRetired))
    }

    /// Where focus lands when the notices control it was on goes away: the
    /// focused pane's inspector toggle, the nearest control below the header,
    /// or, on a page without an inspector, the pane's title.
    fn notice_focus_fallback(&self) -> widget::Id {
        self.workspace
            .focused()
            .map_or_else(widget::Id::unique, |card| {
                if self.pane_has_inspector(card) {
                    card_control_id(card, "inspector.toggle")
                } else {
                    self.card_header_widget_id(card)
                }
            })
    }

    pub(super) fn notice_control_retired(&mut self) -> Task<Message> {
        self.chrome_ui.retiring_notice_control = None;
        Task::none()
    }

    pub(super) fn refocus_after_terminal_save(&mut self, card: CardId) -> Task<Message> {
        if self.chrome_ui.popup == Some(Popup::Notices) && !self.has_chrome_notices() {
            self.chrome_ui.close();
        }
        if self.card_holds_keyboard(card) {
            self.focus_pane_keyboard(card)
        } else {
            Task::none()
        }
    }

    pub(super) fn reconcile_notice_popup(&mut self) -> Task<Message> {
        if self.chrome_ui.popup == Some(Popup::Notices) && !self.has_chrome_notices() {
            self.chrome_ui.close();
            iced::widget::operation::focus(self.notice_focus_fallback()).map(cosmic::Action::App)
        } else {
            Task::none()
        }
    }

    /// The severity the notices control shows, or `None` when there is no
    /// control because there is nothing to show.
    pub(super) fn notice_control_severity(&self) -> Option<NoticeSeverity> {
        if !self.has_chrome_notices() {
            return None;
        }
        // The anchor must carry the actual severity. Collapsing it to a binary
        // `error` flag rendered a completed pull request as an amber warning
        // triangle labelled "Application notices", and `NoticeSeverity`
        // already owns the per-severity glyph.
        let health_severity = self.save_health.as_ref().and_then(|health| {
            (matches!(
                health.health,
                SessionSaveHealth::RetryExhausted { .. } | SessionSaveHealth::WriterUnavailable
            ) || !health.quarantined.is_empty())
            .then_some(NoticeSeverity::Error)
        });
        // From the log, not `self.status`: `update` drains that slot into the
        // log on every message, so reading it here would almost always see
        // `None` and fall back to a warning glyph for an error.
        let seed_severity = (self.has_refused_view_seeds() || self.has_parked_stop_notices())
            .then_some(NoticeSeverity::Warning);
        let recorded_severity = self
            .notices
            .severity()
            .max(health_severity)
            .max(seed_severity)
            .max(
                (self.has_terminal_save_notices() || self.has_close_failure_notices())
                    .then_some(NoticeSeverity::Error),
            );
        Some(recorded_severity.unwrap_or(NoticeSeverity::Warning))
    }

    pub(super) fn attention_is_open(&self) -> bool {
        self.chrome_ui.popup == Some(Popup::Attention)
    }

    /// The journal's own keyboard layer must not veto its explicit action.
    /// Inspect the unchanged navigation predicate with only that popup absent;
    /// restore it immediately, without focus operations or event processing.
    pub(super) fn with_attention_dismissed(&mut self, allowed: impl FnOnce(&Self) -> bool) -> bool {
        if !self.attention_is_open() {
            return false;
        }
        let popup = self.chrome_ui.popup.take();
        let admitted = allowed(self);
        self.chrome_ui.popup = popup;
        admitted
    }

    pub(super) fn close_attention(&mut self) {
        if self.attention_is_open() {
            self.chrome_ui.close();
        }
    }

    fn attention_and_notice_controls(&self) -> Element<'_, Message> {
        widget::row::with_children(
            self.all_inspectors_control()
                .into_iter()
                .chain([
                    self.commands_control(),
                    self.worktrees_control(),
                    self.candidates_control(),
                    self.attention_control(),
                ])
                .chain(self.notice_control()),
        )
        .spacing(space::XXS)
        .into()
    }

    /// Opens the project checkouts, and says so while they are the pane in
    /// focus.
    fn worktrees_control(&self) -> Element<'_, Message> {
        let shown = self.work_ui.shows_worktrees()
            && self
                .workspace
                .focused()
                .and_then(|id| self.card_state(id))
                .is_some_and(|card| card.kind == CardKind::Work);
        let label = workspace_widget::shortcut_tooltip_named(
            workspace_widget::GlobalShortcut::OpenWorktrees,
            &self.settings.keyboard_shortcuts,
            "Worktrees",
        );
        crate::ui_controls::icon_button(Icon::Worktree, label)
            .id(widget::Id::new("worktrees.control"))
            .selected(shown)
            .on_press_maybe((!self.modal_is_open()).then_some(Message::RunCommand(
                workspace_widget::GlobalShortcut::OpenWorktrees,
            )))
            .into()
    }

    /// Opens the palette on the saved commands, and says so while it shows
    /// them.
    fn commands_control(&self) -> Element<'_, Message> {
        let label = workspace_widget::shortcut_tooltip_named(
            workspace_widget::GlobalShortcut::RunSavedCommand,
            &self.settings.keyboard_shortcuts,
            "Commands",
        );
        crate::ui_controls::icon_button(Icon::Command, label)
            .id(widget::Id::new("commands.control"))
            .selected(self.palette_shows_commands())
            .on_press_maybe((!self.modal_is_open()).then_some(Message::RunCommand(
                workspace_widget::GlobalShortcut::RunSavedCommand,
            )))
            .into()
    }

    /// Opens the work agents filed for review, and says so while it is the
    /// pane in focus.
    fn candidates_control(&self) -> Element<'_, Message> {
        let shown = self.work_ui.shows_candidates()
            && self
                .workspace
                .focused()
                .and_then(|id| self.card_state(id))
                .is_some_and(|card| card.kind == CardKind::Work);
        crate::ui_controls::icon_button(Icon::DraftPullRequest, "Candidates")
            .id(widget::Id::new("candidates.control"))
            .selected(shown)
            .on_press_maybe((!self.modal_is_open()).then_some(Message::OpenCandidates))
            .into()
    }

    fn attention_control(&self) -> Element<'_, Message> {
        let control = crate::ui_controls::icon_button(Icon::Inbox, "Attention")
            .id(widget::Id::new(ATTENTION_CONTROL_ID))
            .selected(self.attention_is_open())
            .on_press_maybe(
                (!self.modal_is_open()).then_some(Message::ChromeUi(Action::ToggleAttention)),
            );
        self.chrome_popover(
            Popup::Attention,
            control,
            self.attention_is_open() && !self.modal_is_open(),
        )
    }

    pub(super) fn attention_journal(&self) -> Element<'_, Message> {
        let notices = if self.attention_backend_current() {
            self.attention_notices()
        } else {
            Vec::new()
        };
        let page = self
            .chrome_ui
            .attention_page
            .min(notices.len().saturating_sub(1) / 20);
        let mut entries = Vec::new();
        if !self.attention_backend_current() {
            entries.push(design::caption("The notification backend is not connected. Retained entries cannot be opened until it reconnects.")
                .width(Length::Fill).wrapping(iced::widget::text::Wrapping::WordOrGlyph).into());
        } else if notices.is_empty() {
            entries.push(
                design::caption("No attention entries.")
                    .width(Length::Fill)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
        }
        for (index, notice) in notices.iter().skip(page * 20).take(20).enumerate() {
            let message = crate::notifications::presentation::message(
                &notice.event,
                self.settings.notifications.message_previews,
            );
            let mut paragraphs = vec![
                design::heading(message.title.clone())
                    .width(Length::Fill)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            ];
            if !message.body.is_empty() && message.body != message.title {
                paragraphs.push(
                    design::body(message.body)
                        .width(Length::Fill)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .into(),
                );
            }
            paragraphs.push(
                crate::ui_controls::button::quiet(message.action)
                    .id(widget::Id::new(format!("attention.open.{}", notice.id)))
                    .name(format!(
                        "{} — {} — entry {}",
                        message.action,
                        message.title,
                        page * 20 + index + 1
                    ))
                    .on_press(self.attention_notice_action(notice))
                    .into(),
            );
            let body = widget::column::with_children(paragraphs)
                .spacing(space::XS)
                .width(Length::Fill);
            entries.push(crate::ui_controls::owned(
                self.attention_notice_owner(notice),
                widget::container(body)
                    .padding(space::S)
                    .width(Length::Fill),
            ));
        }
        let mut navigation = Vec::new();
        if page > 0 {
            navigation.push(
                crate::ui_controls::button::quiet("Previous entries")
                    .id(widget::Id::new("attention.previous"))
                    .on_press(Message::ChromeUi(Action::AttentionPage(page - 1)))
                    .into(),
            );
        }
        if (page + 1) * 20 < notices.len() {
            navigation.push(
                crate::ui_controls::button::quiet("More entries")
                    .id(widget::Id::new("attention.next"))
                    .on_press(Message::ChromeUi(Action::AttentionPage(page + 1)))
                    .into(),
            );
        }
        let header = widget::row::with_children(vec![
            design::heading("Attention").width(Length::Fill).into(),
            command(
                Icon::Close,
                "Close Attention",
                widget::Id::new("attention.close"),
                Some(Popup::Attention.close().dismiss()),
            ),
        ])
        .align_y(Alignment::Center)
        .spacing(space::S);
        widget::container(
            widget::column::with_children(vec![
                header.into(),
                // Shrink children are measured in order. Reserve the page
                // controls before the list can consume the remaining height.
                widget::row::with_children(navigation)
                    .spacing(space::S)
                    .into(),
                crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::column::with_children(entries)
                            .spacing(space::XS)
                            .padding(design::with_vertical_rail(iced::Padding::new(0.0))),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                    design::component_base,
                ),
            ])
            .spacing(space::S),
        )
        .padding(space::S)
        .width((self.window_width - 16.0).clamp(160.0, 420.0))
        .max_height(408)
        .into()
    }

    fn notice_control(&self) -> Option<Element<'_, Message>> {
        let severity = self
            .notice_control_severity()
            .or(self.chrome_ui.retiring_notice_control)?;
        let label = match severity {
            NoticeSeverity::Success => "Application notices: success",
            NoticeSeverity::Progress => "Application notices: in progress",
            NoticeSeverity::Warning => "Application notices",
            NoticeSeverity::Error => "Application errors",
        };
        let tone = match severity {
            NoticeSeverity::Success => design::success_color,
            NoticeSeverity::Progress => design::activity_color,
            NoticeSeverity::Warning => design::warning_color,
            NoticeSeverity::Error => design::destructive_color,
        };
        let enabled = !self.modal_is_open();
        // Work under way turns rather than showing a check before it is done.
        let control = match severity.icon() {
            Some(icon) => crate::ui_controls::icon_button(icon, label),
            None => crate::ui_controls::activity_button(tone, label),
        }
        .selected(self.chrome_ui.popup == Some(Popup::Notices))
        .on_press_maybe(enabled.then_some(Message::ChromeUi(Action::ToggleNotices)))
        .id(widget::Id::new(NOTICES_CONTROL_ID))
        .tone(design::Tone::Themed(tone));
        let open = self.chrome_ui.popup == Some(Popup::Notices) && !self.modal_is_open();
        Some(self.chrome_popover(
            Popup::Notices,
            // Keep the wrapper and button shape stable through retirement so
            // their focus state survives. Only a still-retiring control with
            // no newer keyboard layer advertises the handoff marker.
            widget::container(control).id(widget::Id::new(
                if self.chrome_ui.retiring_notice_control.is_some()
                    && !self.has_chrome_notices()
                    && !self.modal_is_open()
                    && !self.palette.is_open()
                    && self.chrome_ui.popup.is_none()
                    && self.chrome_ui.rename.is_none()
                {
                    RETIRING_NOTICES_ID
                } else {
                    "chrome.notices.anchor"
                },
            )),
            open,
        ))
    }

    /// The application notices popup's content: the heading with its
    /// controls, over the notices, newest first.
    pub(super) fn notices_list(&self) -> Element<'_, Message> {
        let mut notices = Vec::with_capacity(self.notices.len() + 1);
        notices.extend(self.terminal_save_notice_views());
        notices.extend(self.close_failure_notice_views());
        for entry in self.notices.recent() {
            if matches!(entry.notice.key, Some(NoticeKey::TerminalSave(_, _))) {
                continue;
            }
            let severity = entry.notice.severity;
            let trailing = super::command_text::trailing_command(&entry.notice.message);
            let mut lines = Vec::new();
            // A closing command takes the notice's whole width, under
            // its Dismiss, with the details after it.
            match &trailing {
                Some(trailing) => {
                    if let Some(prose) = &trailing.prose {
                        lines.push(super::notice_body(prose.clone()));
                    }
                }
                None => lines.push(super::notice_body(&entry.notice.message)),
            }
            let mut extra = Vec::new();
            if entry.worktree_close_retry().is_some() {
                extra.push(super::notice_surface_action(
                    severity,
                    "Retry close",
                    "Retry closing this pane in other windows",
                    widget::Id::new(notice_retry_close_id(entry.id)),
                    Message::RetrySharedWorktreeClose(entry.id),
                ));
            }
            if let Some(NoticeKey::DeviceCopy(copy)) = entry.notice.key {
                let choices = self.device_copy_choices(copy);
                if !choices.is_empty() {
                    // The choices wrap rather than squeeze one another in
                    // the notice's narrow column.
                    extra.push(
                        widget::flex_row(
                            choices
                                .into_iter()
                                .map(|(label, name, message, choice)| {
                                    super::notice_surface_action(
                                        severity,
                                        label,
                                        name,
                                        widget::Id::new(notice_device_copy_id(entry.id, choice)),
                                        message,
                                    )
                                })
                                .collect(),
                        )
                        .spacing(space::XS as u16)
                        .into(),
                    );
                }
            }
            if let Some(trailing) = &trailing {
                extra.push(super::notice_command(
                    severity,
                    trailing.command,
                    widget::Id::new(notice_copy_id(entry.id)),
                ));
            }
            if let Some(details) = &entry.notice.details {
                extra.push(super::notice_surface_details(severity, details));
            }
            if entry.repeats > 1 {
                extra.push(super::notice_surface_detail(
                    severity,
                    format!("Repeated {} times", entry.repeats),
                ));
            }
            let footer = if trailing.is_some() {
                Some(
                    widget::column::with_children(std::mem::take(&mut extra))
                        .spacing(space::XS)
                        .into(),
                )
            } else {
                lines.append(&mut extra);
                None
            };
            let body: Element<'_, Message> = if lines.len() == 1 {
                lines.pop().expect("one line")
            } else {
                widget::column::with_children(lines)
                    .spacing(space::XS)
                    .width(Length::Fill)
                    .into()
            };
            let body = if let Some((worktree, fingerprint)) =
                entry.notice.merged_worktree_acknowledgement()
            {
                let unread = self
                    .project_ui
                    .acknowledged_merged_worktree_notices
                    .get(&worktree)
                    .map(String::as_str)
                    != Some(fingerprint);
                notice_visibility::observe(
                    body,
                    entry.id,
                    self.refresh_ui.focused && unread && !self.modal_is_open(),
                )
            } else {
                body
            };
            notices.push(super::notice_surface_with_footer(
                entry.notice.severity,
                body,
                Some(super::notice_surface_action(
                    entry.notice.severity,
                    "Dismiss",
                    "Dismiss application notice",
                    widget::Id::new(notice_dismiss_id(entry.id)),
                    Message::DismissNotice(entry.id),
                )),
                footer,
                false,
            ));
        }
        if let Some(health) = &self.save_health {
            notices.extend(save_health_views(
                health,
                |card| {
                    self.card_state(card)
                        .map(|card| self.card_display_title(card))
                },
                self.session_recovery_action(),
            ));
        }
        notices.extend(self.refused_view_seeds_notice());
        let mut heading_children = vec![
            design::heading("Application notices")
                .width(Length::Fill)
                .into(),
        ];
        // Persistent save health resolves through saving, like the
        // session writer's notice; Dismiss all applies to the log.
        if self
            .notices
            .recent()
            .any(|entry| !matches!(entry.notice.key, Some(NoticeKey::TerminalSave(_, _))))
        {
            heading_children.push(
                crate::ui_controls::button::quiet("Dismiss all")
                    .id(widget::Id::new(NOTICES_DISMISS_ALL_ID))
                    .name("Dismiss every application notice")
                    .on_press(Message::DismissAllNotices)
                    .into(),
            );
        }
        heading_children.push(command(
            Icon::Close,
            "Close application notices",
            widget::Id::new(NOTICES_CLOSE_ID),
            Some(Popup::Notices.close().dismiss()),
        ));
        let heading = widget::row::with_children(heading_children)
            .align_y(Alignment::Center)
            .spacing(space::S);
        widget::container(
            widget::column::with_children(vec![
                widget::container(heading)
                    .padding(iced::Padding::new(6.0).bottom(0.0))
                    .into(),
                crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::column::with_children(notices)
                            .spacing(space::M)
                            // Each notice ends in a Dismiss control on
                            // its right edge, which the floating thumb
                            // would otherwise cover.
                            .padding(design::with_vertical_rail(iced::Padding::new(6.0).top(0.0))),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                    design::component_base,
                ),
            ])
            .spacing(space::S),
        )
        .width(design::NOTICE_POPOVER_WIDTH)
        .max_height(408)
        .into()
    }

    fn native_header<'a>(
        &'a self,
        start: Element<'a, Message>,
        end: Option<Element<'a, Message>>,
        window_controls: bool,
    ) -> Element<'a, Message> {
        let focused = self
            .core
            .focus_chain()
            .iter()
            .any(|id| Some(*id) == self.core.main_window_id());
        let mut header = widget::header_bar()
            .density(cosmic::cosmic_theme::Density::Compact)
            .focused(focused)
            .maximized(self.core.window.is_maximized)
            .sharp_corners(self.window_corners_sharp())
            .start(start)
            .on_drag(Message::NativeWindowAction(cosmic::app::Action::Drag))
            .on_double_click(Message::NativeWindowAction(cosmic::app::Action::Maximize))
            .on_right_click(Message::NativeWindowAction(
                cosmic::app::Action::ShowWindowMenu,
            ));
        if let Some(end) = end {
            header = header.end(end);
        }
        if window_controls {
            if self.core.window.show_close
                && let Some(window) = self.core.main_window_id()
            {
                header = header.on_close(Message::WindowCloseRequested(window));
            }
            if self.core.window.show_maximize && cosmic::config::show_maximize() {
                header =
                    header.on_maximize(Message::NativeWindowAction(cosmic::app::Action::Maximize));
            }
            if self.core.window.show_minimize && cosmic::config::show_minimize() {
                header =
                    header.on_minimize(Message::NativeWindowAction(cosmic::app::Action::Minimize));
            }
        }
        // The header holding the window controls is the rightmost one: its
        // fill runs to the window edge and the controls stay out of the
        // resize border.
        let inset = if window_controls {
            self.trailing_edge_inset()
                .max(self.window_controls_reach(crate::sidebar::WindowControlsEdge::Trailing))
        } else {
            0.0
        };
        // The header starts where the traffic lights end, should they reach
        // past the projects pane.
        widget::container(header)
            .center_y(design::HEADER_CONTENT_HEIGHT)
            .padding(
                Padding::ZERO
                    .left(self.window_controls_reach(crate::sidebar::WindowControlsEdge::Leading))
                    .right(inset),
            )
            .width(Length::Fill)
            .class(cosmic::theme::Container::Background)
            .into()
    }

    fn workspace_header_width(&self) -> f32 {
        let count = usize::from(self.core.window.show_close)
            + usize::from(self.core.window.show_maximize && cosmic::config::show_maximize())
            + usize::from(self.core.window.show_minimize && cosmic::config::show_minimize());
        let controls = count as f32 * design::WINDOW_CONTROL_SIZE
            // libcosmic's header bar lays the controls out on the
            // desktop's density, so this gap has to follow it too.
            + count.saturating_sub(1) as f32 * f32::from(cosmic::theme::spacing().space_xxs)
            + 12.0;
        let update = self.update_control_width();
        // Same predicate `workflow_header` mounts the notice control behind.
        let notice = if self.has_chrome_notices() {
            design::PRIMARY_CONTROL_SIZE + 2.0
        } else {
            0.0
        };
        let attention = design::PRIMARY_CONTROL_SIZE + 2.0;
        let worktrees = design::PRIMARY_CONTROL_SIZE + 2.0;
        let commands = design::PRIMARY_CONTROL_SIZE + 2.0;
        // Same controls `attention_and_notice_controls` mounts.
        let candidates = design::PRIMARY_CONTROL_SIZE + 2.0;
        // Same predicate `all_inspectors_control` mounts behind.
        let inspectors = if self.strip_inspectors_state().is_some() {
            design::PRIMARY_CONTROL_SIZE + 2.0
        } else {
            0.0
        };
        let width = controls
            + update
            + notice
            + attention
            + worktrees
            + commands
            + candidates
            + inspectors
            + 16.0;
        if self.workspace.viewport_width() > 0.0 {
            width.min(self.workspace.viewport_width())
        } else {
            width
        }
    }

    /// Keeps the hovered tab the one under the pointer as tabs close.
    ///
    /// A tab hears the pointer come over it only when the pointer moves, so
    /// the tab that slides into a closed one's place, where the held width
    /// puts it under the resting pointer, would otherwise show no close
    /// button until the pointer moved: closing tabs one after another
    /// stalled after the first.
    pub(super) fn follow_hovered_tab(&mut self) {
        let Some(hovered) = self.chrome_ui.hovered_tab else {
            self.chrome_ui.hovered_slot = None;
            return;
        };
        let shown: Vec<_> = self.workspace.shown().collect();
        if let Some(slot) = shown.iter().position(|id| *id == hovered) {
            self.chrome_ui.hovered_slot = Some(slot);
            return;
        }
        // Without a hold the tabs have resized, so nothing in particular
        // came to rest under the pointer.
        self.chrome_ui.hovered_tab = self
            .tabs_held()
            .then(|| self.chrome_ui.hovered_slot.and_then(|slot| shown.get(slot)))
            .flatten()
            .copied();
        if self.chrome_ui.hovered_tab.is_none() {
            self.chrome_ui.hovered_slot = None;
        }
    }

    /// Renews a hold the strip has outgrown while the pointer stays on it,
    /// as after a tab was added, another set of tabs shown or the window
    /// narrowed, at the width the strip makes room at now. A hold that
    /// gave way is never revived.
    pub(super) fn refresh_tabs_hold(&mut self) {
        if self.chrome_ui.tabs_hold.is_held() && !self.tabs_held() {
            let (available, width) = self.live_tab_strip_geometry();
            self.chrome_ui
                .tabs_hold
                .take(crate::interaction::hover_hold::HeldWidth::new(
                    width,
                    available,
                    self.workspace.shown(),
                ));
        }
    }

    /// Whether the pointer holds the tab strip as it is now: every tab it
    /// shows was there when the hold was taken.
    fn tabs_held(&self) -> bool {
        let Some(hold) = self.chrome_ui.tabs_hold.get() else {
            return false;
        };
        let (available, _) = self.live_tab_strip_geometry();
        let shown: Vec<_> = self.workspace.shown().collect();
        hold.holds(available, &shown)
    }

    /// The strip's room and the width its tabs share: what they would take
    /// now, unless the pointer holds the width they had (see `tabs_hold`).
    fn tab_strip_geometry(&self) -> (f32, f32) {
        let (available, live) = self.live_tab_strip_geometry();
        let shown: Vec<_> = self.workspace.shown().collect();
        let width =
            crate::tab_strip::tab_width(self.chrome_ui.tabs_hold.get(), live, &shown, available);
        (available, width)
    }

    /// The strip's room and the width its tabs would share now.
    fn live_tab_strip_geometry(&self) -> (f32, f32) {
        // Until the header has laid the strip out, the room is reckoned from
        // the window and the header's other controls.
        let strip = self.chrome_ui.tabs_strip_width.unwrap_or_else(|| {
            self.workspace.viewport_width()
                - self.workspace_header_width()
                - self.window_controls_reach(crate::sidebar::WindowControlsEdge::Leading)
                - self.window_controls_reach(crate::sidebar::WindowControlsEdge::Trailing)
        });
        // The new tab control follows the tabs, after the gap that follows
        // every tab.
        let available = (strip - design::PRIMARY_CONTROL_SIZE).max(0.0);
        // The tabs share one width, as a browser's do, so a title that
        // changes as its agent works moves no other tab, and the tab that
        // slides into a closed one's place comes to rest under the pointer.
        // That width is the one that shows the longest title in full.
        let natural = self
            .workspace
            .shown()
            .filter_map(|id| self.card_chrome.get(&id))
            .map(|chrome| chrome.title_width + TAB_CHROME_WIDTH)
            .fold(design::TAB_MIN_WIDTH, f32::max)
            .clamp(design::TAB_MIN_WIDTH, design::TAB_MAX_WIDTH);
        let width =
            crate::tab_strip::shared_tab_width(self.workspace.shown().count(), natural, available);
        (available, width)
    }

    /// Scrolls the tab strip by the least amount that brings the focused tab
    /// fully into view, and not at all when it is already visible.
    ///
    /// Reveal fires on every focus change, and under focus-follows-mouse that
    /// is every hover. An absolute right-aligning scroll therefore dragged the
    /// strip out from under the pointer.
    pub(super) fn reveal_active_tab(&self) -> Task<Message> {
        let Some(index) = self
            .workspace
            .focused()
            .and_then(|focused| self.workspace.shown().position(|id| id == focused))
        else {
            return Task::none();
        };
        let (available, width) = self.tab_strip_geometry();
        if available <= 0.0 {
            return Task::none();
        }
        // The trailing "new tab" control shares the scrollable row, so a tab
        // revealed flush against the viewport edge would sit underneath it.
        let pitch = width + crate::tab_strip::SPACING;
        let content = self.workspace.shown().count() as f32 * pitch
            + design::PRIMARY_CONTROL_SIZE
            + 2.0 * crate::tab_strip::EDGE_INSET;
        // The strip is `available` and the new tab control.
        let max_offset = (content - available - design::PRIMARY_CONTROL_SIZE).max(0.0);
        if max_offset <= 0.0 {
            // Everything fits; any offset at all would be wrong, except that
            // a strip under the pointer keeps its room until the pointer
            // leaves, and then settles by itself.
            return if self.chrome_ui.tabs_offset > 0.0 && !self.tabs_held() {
                workspace_widget::scroll_to(widget::Id::new("workspace.tabs"), 0.0)
                    .map(cosmic::Action::App)
            } else {
                Task::none()
            };
        }
        let leading = crate::tab_strip::EDGE_INSET + index as f32 * pitch;
        let trailing = leading + width;
        let offset = self.chrome_ui.tabs_offset;
        let target = if leading < offset {
            leading
        } else if trailing > offset + available {
            trailing - available
        } else {
            return Task::none();
        };
        workspace_widget::scroll_to(
            widget::Id::new("workspace.tabs"),
            target.clamp(0.0, max_offset),
        )
        .map(cosmic::Action::App)
    }

    /// One compact navigation strip, independent of pane widths and camera offset.
    pub(super) fn workspace_chrome<'a>(
        &'a self,
        content: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let (_, tab_width) = self.tab_strip_geometry();
        let tabs = self
            .workspace
            .shown()
            .map(|id| self.column_header(id, self.workspace.focused() == Some(id), tab_width))
            .chain(std::iter::once(self.new_tab_control()))
            .collect();
        let generation = self.workspace_view_generation;
        let tabs = crate::tab_strip::reorderable(
            widget::Id::new("workspace.tabs"),
            tabs,
            design::PRIMARY_CONTROL_SIZE,
            design::HEADER_HEIGHT,
            Some(Box::new(|viewport| {
                Message::ChromeUi(Action::TabsScrolled(viewport.absolute_offset().x))
            })),
            crate::tab_strip::Reordering {
                order: self.workspace.shown().collect(),
                tab_width,
                enabled: !self.workspace_inputs_blocked(),
                select: Box::new(Message::FocusCard),
                dropped: Box::new(move |card, before| Message::Viewport {
                    generation,
                    event: WorkspaceViewportEvent::Reordered { card, before },
                }),
            },
            Some(crate::tab_strip::Hover {
                // Answered while the pointer stays, whether or not the hold
                // still fits the strip: `refresh_tabs_hold` renews it.
                held: self.chrome_ui.tabs_hold.is_held(),
                on_hover: Box::new(|over| Message::ChromeUi(Action::TabsHover(over))),
            }),
        );
        let actions = widget::row::with_children(self.workflow_header())
            .spacing(space::XXS)
            .align_y(Alignment::Center);
        // Reported on the first layout and whenever the strip's size changes.
        let tabs = iced::widget::sensor(tabs)
            .on_resize(|size: iced::Size| Message::ChromeUi(Action::TabsMeasured(size.width)));
        let header = self.native_header(tabs.into(), Some(actions.into()), true);
        // Its tips open over the panes, and a browser page draws over what
        // the window draws.
        #[cfg(feature = "integrated-browser")]
        let header = self.chrome_tips(super::chrome_tip::TipSource::TitleBar, header);
        widget::column::with_children(vec![header, crate::design::horizontal_rule(), content])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    /// The header's controls beside the window controls: attention and
    /// notices, then the update control right of them. The tab strip names
    /// every pane and marks the focused one, so there is no separate pager,
    /// and each pane carries its own inspector toggle.
    pub(super) fn workflow_header(&self) -> Vec<Element<'_, Message>> {
        self.slots_add_control()
            .into_iter()
            .chain(self.slots_control())
            .chain([
                self.attention_and_notice_controls(),
                widget::row::with_children(self.update_control()).into(),
            ])
            .collect()
    }

    /// Whether channel `id` has a name someone gave it, which clearing can
    /// give back to its conversation.
    fn channel_has_given_name(&self, id: crate::model::ChannelId) -> bool {
        self.durable.channels.iter().any(|channel| {
            channel.id == id
                && channel.title_source == crate::model::ChannelTitleSource::Manual
                && !channel.title.is_empty()
        })
    }

    /// Gives channel `id` back the name its conversation gives it, which an
    /// empty rename asks for. The channel shows as new until its primary
    /// chat, in whichever window runs it, offers that name again.
    fn use_automatic_channel_name(&mut self, id: crate::model::ChannelId) -> Task<Message> {
        let restore = self.dismiss_rename();
        let Some(channel) = Arc::make_mut(&mut self.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == id)
        else {
            return restore;
        };
        // As the registry shows a cleared name: the one an agent gave the
        // channel, or else empty, which any automatic name may fill.
        let agent = self.channel_ui.agent_names.get(&id).cloned();
        match &agent {
            Some(name) => {
                channel.title.clone_from(name);
                channel.title_source = crate::model::ChannelTitleSource::Agent;
            }
            None => channel.title.clear(),
        }
        self.publish_model_edit(crate::workspace_model::ModelEdit::RetitleChannel {
            id,
            title: String::new(),
        });
        if agent.is_none() {
            self.offer_channel_name_again(id);
        }
        self.refresh_sidebar_channels();
        self.persist();
        Task::batch([
            restore,
            self.sync_chrome(),
            self.refresh_channel_title_suggestions(),
        ])
    }

    /// Gives pane `id` back its own title, which an empty rename asks for:
    /// what its terminal, page or conversation calls it. Publishing the pane
    /// without its name clears the name in every window.
    fn use_automatic_pane_name(&mut self, id: CardId) -> Task<Message> {
        let restore = self.dismiss_rename();
        if self.chrome_ui.user_titles.remove(&id).is_none() {
            return restore;
        }
        self.chrome_ui.published_titles.remove(&id);
        if let Some(card) = self.card_state(id) {
            let presentation = self.card_display_title(card).to_owned();
            let _ = self.workspace.rename_card(id, presentation);
        }
        self.refresh_attention_card_rows();
        self.persist();
        Task::batch([restore, self.sync_chrome(), self.save_settings_task(false)])
    }

    /// A pane named before a card kept its own title under its name took the
    /// name as its title too, so clearing the name would show it again. Each
    /// such card starts over from what its kind is titled before its runtime
    /// names it, which the runtime's next title replaces.
    pub(super) fn forget_names_taken_as_titles(&mut self) {
        let user_titles = &self.chrome_ui.user_titles;
        if !self
            .durable
            .cards
            .iter()
            .any(|card| user_titles.get(&card.id) == Some(&card.title))
        {
            return;
        }
        for card in Arc::make_mut(&mut self.durable).cards.iter_mut() {
            if user_titles.get(&card.id) == Some(&card.title) {
                card.title = untitled_card_title(&card.kind).to_owned();
            }
        }
    }

    /// The rename field's placeholder, its caption, and the label of the
    /// button that submits it (none while submitting does nothing), for pane
    /// `id` with a `blank` draft or not. A blank draft gives back the name an
    /// agent gave the pane, or else its own title, which the placeholder
    /// shows.
    pub(super) fn pane_rename_copy(
        &self,
        id: CardId,
        blank: bool,
    ) -> (Cow<'_, str>, &'static str, Option<&'static str>) {
        let given = self.chrome_ui.user_titles.get(&id).map(String::as_str);
        let agent = self.chrome_ui.agent_names.get(&id).map(String::as_str);
        let revealed = agent.or_else(|| {
            self.card_state(id)
                .map(|card| self.card_own_title(card))
                .filter(|own| !own.is_empty() && Some(*own) != given)
        });
        (
            revealed.map_or("Pane name".into(), Cow::Borrowed),
            match (blank, given.is_some(), agent.is_some()) {
                (false, true, true) => "Clear the name to use the one an agent gave it.",
                (false, true, false) => "Clear the name to use the pane's automatic title.",
                (false, false, true) => "An agent named this pane. A name you give shows instead.",
                (false, false, false) => "",
                (true, true, true) => "The pane takes the name an agent gave it.",
                (true, true, false) => "The pane goes back to its automatic title.",
                (true, false, true) => {
                    "Name cannot be blank. An agent named this pane; a name you give shows instead."
                }
                (true, false, false) => "Name cannot be blank.",
            },
            match (blank, given.is_some(), agent.is_some()) {
                (false, ..) => Some("Rename"),
                (true, true, true) => Some("Use agent's name"),
                (true, true, false) => Some("Use automatic name"),
                // Nothing to clear: the person gave the pane no name.
                (true, false, _) => None,
            },
        )
    }

    /// The rename field's placeholder, its caption, and the label of the
    /// button that submits it (none while submitting does nothing), for
    /// channel `id` with a `blank` draft or not. A blank draft gives back the
    /// conversation's name, which the placeholder shows where it is known.
    pub(super) fn channel_rename_copy(
        &self,
        id: crate::model::ChannelId,
        blank: bool,
    ) -> (Cow<'_, str>, &'static str, Option<&'static str>) {
        let given = self.channel_has_given_name(id);
        let agent = self.channel_ui.agent_names.get(&id).map(String::as_str);
        let automatic = self.automatic_channel_name(id);
        (
            agent
                .or(automatic)
                .map_or("Channel name".into(), Cow::Borrowed),
            match (blank, given, agent, automatic) {
                (false, true, Some(_), _) => "Clear the name to use the one an agent gave it.",
                (false, true, None, _) => "Clear the name to use its conversation's name.",
                (false, false, Some(_), _) => {
                    "An agent named this channel. A name you give shows instead."
                }
                (false, false, None, _) => "",
                (true, true, Some(_), _) => "The channel takes the name an agent gave it.",
                (true, false, Some(_), _) => {
                    "Name cannot be blank. An agent named this channel; a name you give shows instead."
                }
                (true, _, _, Some(_)) => "The channel takes its conversation's name.",
                (true, _, _, None) => "The channel stays unnamed until its conversation names it.",
            },
            match (blank, given, agent) {
                (false, ..) => Some("Rename"),
                (true, true, Some(_)) => Some("Use agent's name"),
                (true, true, None) => Some("Use automatic name"),
                // Nothing to clear: the person gave the channel no name.
                (true, false, _) => None,
            },
        )
    }

    pub(super) fn pane_rename_surface(&self) -> Option<Element<'_, Message>> {
        let (target, draft) = self.chrome_ui.rename.as_ref()?;
        let blank = normalize_card_name(draft).is_none();
        // Clearing a given name gives a channel back the name its
        // conversation gives it, and a pane its own title.
        let (placeholder, caption, submit) = match target {
            RenameTarget::Pane(id) => self.pane_rename_copy(*id, blank),
            RenameTarget::Channel(id) => self.channel_rename_copy(*id, blank),
        };
        let hold = self.workspace_write_hold_reason();
        let caption = hold.unwrap_or(caption);
        let submit = submit.filter(|_| hold.is_none());
        Some(
            widget::container(
                widget::column::with_children(vec![
                    design::heading(match target {
                        RenameTarget::Pane(_) => "Rename pane",
                        RenameTarget::Channel(_) => "Rename channel",
                    })
                    .into(),
                    crate::ui_controls::field::text(placeholder, draft)
                        .id(widget::Id::new(RENAME_INPUT))
                        .on_input(|value| Message::ChromeUi(Action::RenameChanged(value)))
                        .on_submit(|_| Message::ChromeUi(Action::RenameSubmit))
                        .into(),
                    design::caption(caption).into(),
                    widget::row::with_children(vec![
                        crate::ui_controls::button::secondary("Cancel")
                            .on_press(Message::ChromeUi(Action::RenameCancel))
                            .into(),
                        crate::ui_controls::button::primary(submit.unwrap_or("Rename"))
                            .on_press_maybe(submit.map(|_| Message::ChromeUi(Action::RenameSubmit)))
                            .into(),
                    ])
                    .spacing(space::XS)
                    .into(),
                ])
                .spacing(space::S),
            )
            .padding(space::M)
            .width(RENAME_WIDTH)
            .class(super::palette_ui::overlay_card())
            .into(),
        )
    }

    /// The mark that names a card wherever the card itself is shown: its tab
    /// and the inspector heading. Agents wear their provider's mark, whether
    /// they run in a native chat or a terminal.
    pub(super) fn card_icon(&self, id: CardId) -> widget::icon::Handle {
        let kind = self.card_state(id).map(|card| &card.kind);
        let generic = || self.card_labels(kind).icon.handle();
        match kind {
            Some(CardKind::Repository(_)) => crate::ui_controls::ceditor_icon(),
            Some(CardKind::Chat(session)) => {
                crate::ui_controls::provider_icon(session.launch.provider)
            }
            Some(CardKind::Terminal(session)) => self
                .sidebar_state
                .card_activity(id)
                .map(|activity| activity.provider)
                .or_else(|| crate::agent::Provider::recognize_launch(&session.launch))
                .map_or_else(generic, crate::ui_controls::provider_icon),
            _ => generic(),
        }
    }

    /// What a tab says about its pane besides its title, if anything: the
    /// line its tip adds and the mark that stands in for the card's own.
    pub(super) fn tab_status(&self, id: CardId, starting: &'static str) -> Option<TabStatus> {
        let busy = |label: &'static str| TabStatus {
            label: Cow::Borrowed(label),
            mark: TabMark::Spinner,
        };
        let from_pair = |(label, busy): (&'static str, bool)| TabStatus {
            label: Cow::Borrowed(label),
            mark: if busy {
                TabMark::Spinner
            } else {
                TabMark::Warning
            },
        };
        match self.cards.get(&id) {
            _ if self.close_waiting_its_turn(id) => Some(busy("Waiting to close")),
            _ if self.terminal_close_in_progress(id) => Some(busy("Checking before closing")),
            _ if self.pane_transfer_pending(id) => Some(busy("Moving to channel")),
            _ if self.reopen_preparing(id) => Some(busy("Reopening conversation")),
            _ if self.first_send_held(id) => Some(busy("Waiting to send")),
            _ if self.terminal_switch_pending(id) => Some(busy("Switching to native chat")),
            _ if self.chat_account_move_pending(id) => Some(busy("Moving account")),
            _ if self.chat_start_pending(id) => Some(busy("Updating conversation")),
            _ if self.saved_terminal_current(id).is_some() => {
                self.saved_terminal_status(id).map(from_pair)
            }
            Some(CardRuntime::Loading) if self.startup_terminal_tab_status(id).is_some() => self
                .startup_terminal_tab_status(id)
                .flatten()
                .map(from_pair),
            None | Some(CardRuntime::Loading) => Some(busy(starting)),
            // A terminal waiting for its device keeps its own mark, as a
            // waiting chat does: nothing in it went wrong, and the pane
            // already says what it waits for.
            Some(CardRuntime::Failed(_)) if self.terminal_rejoin_state(id).is_some() => {
                let state = self.terminal_rejoin_state(id).expect("checked above");
                Some(TabStatus {
                    label: Cow::Owned(self.terminal_rejoin_title(id, state)),
                    mark: TabMark::Own,
                })
            }
            Some(CardRuntime::Failed(_)) => Some(TabStatus {
                label: Cow::Borrowed("Unavailable"),
                mark: TabMark::Warning,
            }),
            #[cfg(feature = "integrated-browser")]
            Some(CardRuntime::Browser(browser))
                if browser.lifecycle == BrowserLifecycle::Restoring =>
            {
                Some(busy("Restoring"))
            }
            #[cfg(feature = "integrated-browser")]
            Some(CardRuntime::Browser(browser)) if browser.load_state.is_some() => {
                Some(busy("Loading"))
            }
            _ => None,
        }
    }

    fn column_header(&self, id: CardId, focused: bool, width: f32) -> Element<'_, Message> {
        let card = self.card_state(id);
        let labels = self.card_labels(card.map(|card| &card.kind));
        let chrome = self.card_chrome.get(&id);
        let title = chrome.map_or_else(
            || card.map_or("Column", |card| self.card_display_title(card)),
            |chrome| chrome.title.as_str(),
        );
        let focus_id = self.card_header_widget_id(id);
        let caption = chrome
            .map(|chrome| Cow::Borrowed(chrome.caption.as_str()))
            .or_else(|| card.map(|card| card_kind_caption(&card.kind)));
        let compact = width < design::TAB_MIN_WIDTH;
        // A terminal's number, which only a tab titled as another shows,
        // stays in sight after its title at every width while the title
        // fades, as "(4)" rather than leading it, where it read as a count.
        let suffix = chrome.and_then(|chrome| chrome.terminal_ordinal_suffix.as_deref());
        let visible_title = suffix
            .and_then(|suffix| title.strip_suffix(suffix))
            .unwrap_or(title);
        let status = self.tab_status(id, labels.starting);
        // A status takes the place of the tab's mark, as a browser's loading
        // or crashed tab does, rather than a slot after the title: on a
        // shrunk tab every trailing icon is title the reader cannot see.
        let mark: Element<'_, Message> = match status.as_ref().map(|status| status.mark) {
            Some(TabMark::Spinner) => crate::ui_controls::activity_spinner(
                design::TAB_STATUS_ICON_SIZE as f32,
                design::accent_color,
            ),
            Some(TabMark::Warning) => Icon::Warning
                .handle()
                .icon()
                .size(design::TAB_STATUS_ICON_SIZE)
                .into(),
            Some(TabMark::Own) | None => {
                self.card_icon(id).icon().size(design::ROW_ICON_SIZE).into()
            }
        };
        let mut title_children = vec![
            widget::container(mark)
                .center_x(f32::from(design::ROW_ICON_SIZE))
                .into(),
            crate::ui_controls::fade_text(visible_title)
                .width(Length::Fill)
                .into(),
        ];
        if let Some(suffix) = suffix {
            title_children.push(
                design::caption(suffix.trim())
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        let title_control = widget::button::custom(
            widget::row::with_children(title_children)
                .spacing(if compact { space::XS } else { space::S })
                .align_y(Alignment::Center)
                .height(Length::Fill),
        )
        .id(focus_id)
        .name(chrome.map_or_else(
            || {
                Cow::Owned(card_accessible_name(
                    labels.type_label,
                    title,
                    caption.as_deref().unwrap_or(""),
                    focused,
                ))
            },
            |chrome| Cow::Borrowed(chrome.accessible_name(focused)),
        ))
        .class(column_title_style())
        .padding([0.0, space::XS])
        .width(Length::Fill)
        .height(Length::Fill)
        .on_press(Message::FocusCard(id));
        let tip = chrome.map_or_else(
            || {
                Cow::Owned(match caption {
                    Some(caption) => format!("{title}\n{caption}"),
                    None => title.to_owned(),
                })
            },
            |chrome| Cow::Borrowed(chrome.tooltip.as_str()),
        );
        let attention = self.sidebar_state.card_attention(id);
        let tip = if attention != sidebar::AttentionSummary::default() {
            let mut tip = format!("{tip}\n{}", attention.description());
            if attention.unread != 0
                && self.settings.notifications.message_previews
                && let Some(preview) = card
                    .and_then(super::notification_ui::card_session)
                    .and_then(|session| self.notification_ui.previews.get(&session))
            {
                tip.push('\n');
                tip.push_str(&preview.text);
            }
            Cow::Owned(tip)
        } else {
            tip
        };
        // The mark the status replaced had no tip of its own, so the tab's
        // says what the status is.
        let tip = match status {
            Some(TabStatus { label, .. }) => Cow::Owned(format!("{tip}\n{label}")),
            None => tip,
        };
        let tip = match self.slots_tab_note(id) {
            Some(note) => Cow::Owned(format!("{tip}\n{note}")),
            None => tip,
        };
        let mut children = vec![tooltip(crate::reorder::handle(title_control, id), tip)];
        // In the workspace, the tab names its slot, and marks the one what
        // is opened next goes into.
        if let Some(mark) = self.slots_tab_mark(id) {
            children.insert(0, mark);
        }
        // A pane shown in another project's channel than the one it works in
        // says so at every width, so no one mistakes whose files it edits.
        if let Some(works_in) = chrome.and_then(|chrome| chrome.works_in.as_deref()) {
            children.push(tooltip(
                crate::ui_controls::passive_icon(
                    Icon::Folder.handle(),
                    design::TAB_STATUS_ICON_SIZE,
                ),
                works_in,
            ));
        }
        if let Some(target) = self.dictation_microphone_in(id) {
            // The microphone is on for this chat, wherever its tab is.
            children.push(
                crate::ui_controls::icon_button(Icon::Microphone, "Microphone on: stop dictating")
                    .selected(true)
                    .tone(crate::design::Tone::Themed(design::accent_color))
                    .id(card_control_id(id, "stop-dictating"))
                    .on_press(Message::ChatUi(chat_ui::Action::DictationStop(target)))
                    .into(),
            );
        }
        if let Some(indicator) = sidebar::attention_indicator(attention) {
            children.push(indicator);
        }
        // A shrunk tab keeps its room for the title: the switch stays in
        // the tab's menu, where the close control has no equivalent.
        if focused && !compact && self.chat_switch_available(id) {
            let blocker = self.chat_switch_blocker(id);
            let ready = blocker.is_none();
            children.push(command(
                if matches!(card.map(|state| &state.kind), Some(CardKind::Chat(_))) {
                    Icon::Terminal
                } else {
                    Icon::Chat
                },
                blocker.unwrap_or_else(|| Cow::Borrowed(self.chat_switch_label(id))),
                card_control_id(id, "switch"),
                ready.then_some(Message::ChatUi(chat_ui::Action::Switch(id))),
            ));
        }
        if (focused || self.chrome_ui.hovered_tab == Some(id))
            && width >= crate::tab_strip::SHRUNK_TAB_WIDTH
        {
            children.push(command(
                Icon::Close,
                {
                    let label = if self.is_workspace_slot(id) {
                        Cow::Owned(format!("Remove {title} from workspace"))
                    } else {
                        chrome.map_or_else(
                            || Cow::Owned(card_close_name(labels.type_label, title)),
                            |chrome| Cow::Borrowed(chrome.close_name.as_str()),
                        )
                    };
                    if focused {
                        workspace_widget::shortcut_tooltip_named(
                            workspace_widget::GlobalShortcut::CloseFocusedCard,
                            &self.settings.keyboard_shortcuts,
                            label.into_owned(),
                        )
                        .into()
                    } else {
                        crate::interaction::TipBody::from(label)
                    }
                },
                chrome.map_or_else(
                    || card_control_id(id, "close"),
                    |chrome| chrome.close_id.clone(),
                ),
                self.close_control_enabled(id)
                    .then(|| self.close_control_message(id)),
            ));
        }
        let tab = crate::tab_strip::middle_click_close(
            widget::container(
                widget::row::with_children(children)
                    .align_y(Alignment::Center)
                    .height(Length::Fill)
                    .spacing(space::XXS)
                    .width(Length::Fill),
            )
            .padding([0.0, space::XS])
            .height(design::PRIMARY_CONTROL_SIZE)
            .id(chrome.map_or_else(
                || card_control_id(id, "tab"),
                |chrome| chrome.tab_id.clone(),
            ))
            .width(width)
            .class(cosmic::theme::Container::custom(move |theme| {
                column_tab_style(theme, focused, self.chrome_ui.hovered_tab == Some(id))
            })),
            self.close_control_message(id),
        );
        let tab = iced::widget::mouse_area(tab)
            .on_enter(Message::ChromeUi(Action::HoverTab(Some(id))))
            .on_exit(Message::ChromeUi(Action::UnhoverTab(id)));
        crate::interaction::context_menu_lazy(tab, move || {
            widget::menu::items(
                &pane_menu_bindings(
                    id,
                    focused,
                    self.is_workspace_slot(id),
                    &self.settings.keyboard_shortcuts,
                ),
                self.pane_menu_entries(id),
            )
        })
    }

    /// The tab menu of pane `id`.
    fn pane_menu_entries(&self, id: CardId) -> Vec<widget::menu::Item<PaneMenu, String>> {
        // An application page, such as Settings, is one per window and
        // belongs to no folder, so it has no copy to make and no path.
        let page = self
            .card_state(id)
            .is_some_and(|card| card.kind.is_utility());
        let mut entries: Vec<widget::menu::Item<PaneMenu, String>> =
            vec![widget::menu::Item::Button(
                "Rename…".into(),
                Some(Icon::Rename.handle()),
                PaneMenu(id, PaneMenuCommand::Rename),
            )];
        if !page {
            entries.extend([
                widget::menu::Item::Button(
                    "Clone pane".into(),
                    Some(Icon::Copy.handle()),
                    PaneMenu(id, PaneMenuCommand::Clone),
                ),
                widget::menu::Item::Divider,
                widget::menu::Item::Button(
                    "Copy path".into(),
                    Some(Icon::CopyPath.handle()),
                    PaneMenu(id, PaneMenuCommand::CopyPath),
                ),
                widget::menu::Item::Button(
                    "Reveal in Projects".into(),
                    Some(Icon::OpenFolder.handle()),
                    PaneMenu(id, PaneMenuCommand::Reveal),
                ),
            ]);
        }
        if self.chat_switch_available(id) && self.chat_switch_ready(id) {
            entries.push(widget::menu::Item::Button(
                self.chat_switch_label(id).into(),
                None,
                PaneMenu(id, PaneMenuCommand::Switch),
            ));
        }
        if let Some(target) = self.chat_fork_target(id) {
            entries.push(widget::menu::Item::Button(
                "Fork conversation…".into(),
                None,
                PaneMenu(id, PaneMenuCommand::Fork(target)),
            ));
        }
        if let Some(target) = self.chat_changes_target(id) {
            entries.push(widget::menu::Item::Button(
                "Review file changes".into(),
                None,
                PaneMenu(id, PaneMenuCommand::ReviewChanges(target)),
            ));
        }
        // The project the pane is shown in keeps its channels at hand; other
        // projects' channels are one picker away rather than lengthening the
        // menu with every project's.
        let destinations = self.pane_move_destinations(id);
        // A pane shown away from the project it works in can always go back,
        // even when that project has no channel left to take it.
        let back = self.pane_move_back_project(id).and_then(|project| {
            self.sidebar_model
                .project(project)
                .map(|listed| (project, listed.name.clone()))
        });
        if !destinations.is_empty() || back.is_some() {
            entries.push(widget::menu::Item::Divider);
        }
        if let Some((project, name)) = back {
            entries.push(widget::menu::Item::Button(
                format!("Move back to {name}"),
                None,
                PaneMenu(id, PaneMenuCommand::MoveBack(project)),
            ));
        }
        let shown_in = self.pane_move_shown_in(id);
        let (here, elsewhere): (Vec<_>, Vec<_>) = destinations
            .into_iter()
            .partition(|channel| Some(channel.repository.as_path()) == shown_in);
        if here.len() <= 5 {
            entries.extend(here.into_iter().map(|channel| {
                widget::menu::Item::Button(
                    format!("Move to {}", self.pane_move_destination_label(id, channel)),
                    None,
                    PaneMenu(id, PaneMenuCommand::MoveTo(channel.id)),
                )
            }));
            if !elsewhere.is_empty() {
                entries.push(widget::menu::Item::Button(
                    "Move to another project's channel…".into(),
                    None,
                    PaneMenu(id, PaneMenuCommand::MoveToAnotherProject),
                ));
            }
        } else {
            entries.push(widget::menu::Item::Button(
                "Move to channel…".into(),
                None,
                PaneMenu(id, PaneMenuCommand::MoveToChannel),
            ));
        }
        entries.push(widget::menu::Item::Divider);
        // In the workspace, the other panes belong to other places: closing
        // them all from here would end sessions this pane has nothing to do
        // with.
        if self.is_workspace_slot(id) {
            if let Some(label) = self.slot_home_label(id) {
                entries.push(widget::menu::Item::Button(
                    label.into(),
                    Some(Icon::Open.handle()),
                    PaneMenu(id, PaneMenuCommand::OpenInChannel),
                ));
            }
            entries.push(widget::menu::Item::Button(
                "Remove from workspace".into(),
                Some(Icon::Minus.handle()),
                PaneMenu(id, PaneMenuCommand::RemoveFromWorkspace),
            ));
            entries.push(widget::menu::Item::Button(
                "Close pane".into(),
                Some(Icon::Close.handle()),
                PaneMenu(id, PaneMenuCommand::Close),
            ));
            return entries;
        }
        entries.extend([
            widget::menu::Item::Button(
                "Close other panes".into(),
                Some(Icon::Close.handle()),
                PaneMenu(id, PaneMenuCommand::CloseOthers),
            ),
            widget::menu::Item::Button(
                "Close panes to the right".into(),
                Some(Icon::Close.handle()),
                PaneMenu(id, PaneMenuCommand::CloseToRight),
            ),
            widget::menu::Item::Button(
                "Close pane".into(),
                Some(Icon::Close.handle()),
                PaneMenu(id, PaneMenuCommand::Close),
            ),
        ]);
        entries
    }

    /// The navigation row the context rail speaks for: the active worktree's
    /// own row, so the rail reads one worktree rather than re-deriving it.
    pub(super) fn context_rail_indicators(&self) -> sidebar::WorktreeIndicators<'_> {
        let Some(key) = self.sidebar_state.active_worktree() else {
            return sidebar::WorktreeIndicators::default();
        };
        self.sidebar_model
            .projects
            .iter()
            .find(|project| project.id == key.project_id)
            .and_then(|project| {
                project
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.id == key.worktree_id)
            })
            .map(sidebar::worktree_indicators)
            .unwrap_or_default()
    }
}
