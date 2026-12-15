//! Pane-level retention for workspace cards.
//!
//! Computes a window-wide [`GlobalPaneEnv`] hash once per `Cagents::view()` and
//! combines it with per-pane shell and content fingerprints so unchanged
//! workspace panes skip element construction, widget diffing, layout, and
//! `Tree::take_all_named()` sweeps.

use std::hash::{Hash as _, Hasher as _};

use super::*;
use crate::workspace_widget::CardElement;

#[cfg(test)]
thread_local! {
    /// How many times a retained terminal pane's `build` closure ran.
    static TERMINAL_PANE_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn terminal_pane_builds() -> usize {
    TERMINAL_PANE_BUILDS.with(std::cell::Cell::get)
}

/// Global window/app view environment hashed once per `Cagents::view()` and
/// folded into every retained pane's fingerprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GlobalPaneEnv {
    hash: u64,
    pub(super) slots_shown: bool,
    pub(super) has_multiple_panes: bool,
}

impl Cagents {
    pub(super) fn global_pane_env(&self, has_multiple_panes: bool) -> GlobalPaneEnv {
        let slots_shown = self.slots_shown();
        let mut hasher = crate::fingerprint::hasher();
        self.settings.app_theme.hash(&mut hasher);
        let system = self.core.system_theme().cosmic();
        system.is_dark.hash(&mut hasher);
        system.is_high_contrast.hash(&mut hasher);
        std::mem::discriminant(&self.settings.terminal_theme).hash(&mut hasher);
        if let crate::terminal::TerminalTheme::Custom(palette) = self.settings.terminal_theme {
            palette.foreground.rgb().hash(&mut hasher);
            palette.background.rgb().hash(&mut hasher);
            palette.cursor.rgb().hash(&mut hasher);
            for color in palette.ansi {
                color.rgb().hash(&mut hasher);
            }
            palette.light.hash(&mut hasher);
        }
        effective_surface_scale(self.window_scale_factor, self.settings.ui_scale)
            .to_bits()
            .hash(&mut hasher);
        self.refresh_ui.focused.hash(&mut hasher);
        self.modal_is_open().hash(&mut hasher);
        self.workspace_inputs_blocked().hash(&mut hasher);
        self.workspace_write_hold_reason().hash(&mut hasher);
        self.workspace_view_generation.hash(&mut hasher);
        slots_shown.hash(&mut hasher);
        has_multiple_panes.hash(&mut hasher);
        self.body_height().to_bits().hash(&mut hasher);
        self.workspace.viewport_width().to_bits().hash(&mut hasher);
        self.settings
            .default_column_fraction
            .to_bits()
            .hash(&mut hasher);
        self.trailing_edge_inset().to_bits().hash(&mut hasher);
        workspace_widget::primary_shortcut(
            workspace_widget::GlobalShortcut::ToggleInspector,
            &self.settings.keyboard_shortcuts,
        )
        .hash(&mut hasher);
        self.terminal_review_card.is_some().hash(&mut hasher);
        self.terminal_review_revision.hash(&mut hasher);
        crate::device::is_remote().hash(&mut hasher);
        self.settings.terminal_font_size.to_bits().hash(&mut hasher);
        self.settings.terminal_font_family.hash(&mut hasher);
        self.settings
            .terminal_line_height
            .to_bits()
            .hash(&mut hasher);
        self.settings.terminal_padding.to_bits().hash(&mut hasher);
        self.settings.terminal_scroll_size.hash(&mut hasher);
        self.settings
            .terminal_scroll_speed
            .to_bits()
            .hash(&mut hasher);
        std::mem::discriminant(&self.settings.terminal_cursor_style).hash(&mut hasher);
        GlobalPaneEnv {
            hash: hasher.finish(),
            slots_shown,
            has_multiple_panes,
        }
    }

    /// Hashes the outer card shell inputs shared by retained panes: focus,
    /// attention, input/write guards, splitter geometry, closed inspector
    /// chrome, and slot framing.
    fn hash_card_shell(
        &self,
        id: CardId,
        focused: bool,
        env: GlobalPaneEnv,
        hasher: &mut impl std::hash::Hasher,
    ) {
        env.hash.hash(hasher);
        id.hash(hasher);
        focused.hash(hasher);
        let hover_focused = self.hover_focused(id);
        hover_focused.hash(hasher);
        let attention = self.sidebar_state.has_card_update(id) && (!focused || hover_focused);
        attention.hash(hasher);
        self.pane_content_inputs_blocked(id).hash(hasher);
        self.pane_layout_write_held(id).hash(hasher);

        let card = self.card_state(id);
        let chrome = self.card_chrome.get(&id);
        card.is_some().hash(hasher);
        if let Some(state) = card {
            state.title.hash(hasher);
        }
        chrome.is_some().hash(hasher);
        if let Some(chrome) = chrome {
            chrome.resize_name.hash(hasher);
        } else if let Some(state) = card {
            self.card_display_title(state).hash(hasher);
        }

        if card.is_some() && env.has_multiple_panes {
            let limits = self.workspace.card_resize_limits(id);
            let width = self
                .workspace
                .geometry()
                .card(id)
                .map_or(limits.minimum, |card| card.width());
            limits.minimum.to_bits().hash(hasher);
            limits.maximum.to_bits().hash(hasher);
            width.to_bits().hash(hasher);
        }

        let inspector = card.is_some() && self.pane_has_inspector(id);
        inspector.hash(hasher);
        if inspector {
            let railed = self.pane_inspectors.is_railed(id);
            railed.hash(hasher);
            (self.workspace.card_at_viewport_edge() == Some(id)).hash(hasher);
            if railed {
                self.inspector_rail_summary(id).hash(hasher);
            }
        }

        if env.slots_shown {
            self.hash_slot_frame(id, hasher);
        }
    }

    /// Computes the exact retention fingerprint for a live `CardRuntime::Terminal`
    /// pane with no open inspector or saved-terminal placeholder.
    pub(super) fn terminal_pane_fingerprint(
        &self,
        id: CardId,
        focused: bool,
        env: GlobalPaneEnv,
        handle: &TerminalSurface,
    ) -> u64 {
        let mut hasher = crate::fingerprint::hasher();
        self.hash_card_shell(id, focused, env, &mut hasher);

        handle.terminal_id().hash(&mut hasher);
        (self.terminal_review_card == Some(id)).hash(&mut hasher);
        self.workspace.width_is_settled(id).hash(&mut hasher);

        let working_directory = self
            .terminal_working_directories
            .get(&id)
            .map(PathBuf::as_path)
            .or_else(|| {
                self.card_state(id).and_then(|card| match &card.kind {
                    CardKind::Terminal(session) => Some(session.launch.working_directory.as_path()),
                    _ => None,
                })
            });
        working_directory.hash(&mut hasher);

        let close_pending = self.terminal_close_pending(id);
        let closing_terminal = self.closed_terminal_cards.contains(&id) || close_pending;
        closing_terminal.hash(&mut hasher);
        close_pending.hash(&mut hasher);
        let retry_pending = self.terminal_retry_pending(id);
        retry_pending.hash(&mut hasher);
        self.automation_pane_needs_open(id).hash(&mut hasher);
        self.terminal_switch_pending(id).hash(&mut hasher);

        self.hash_terminal_find(id, &mut hasher);
        self.hash_terminal_context(id, &mut hasher);
        self.hash_terminal_save_notice(id, &mut hasher);
        self.hash_automation_request_heads(id, &mut hasher);

        let ended_terminal = self.ended_terminal(id);
        ended_terminal.is_some().hash(&mut hasher);
        if let Some(session) = ended_terminal.filter(|_| !closing_terminal) {
            1u8.hash(&mut hasher);
            self.hash_ended_terminal_footer(id, session, retry_pending, &mut hasher);
        } else if !closing_terminal {
            2u8.hash(&mut hasher);
            handle
                .agent_activity()
                .and_then(|activity| activity.last_scheduled_at)
                .hash(&mut hasher);
        } else {
            0u8.hash(&mut hasher);
        }

        hasher.finish()
    }

    /// Builds an owned `'static` widget tree for a retained terminal pane,
    /// sharing the exact same body, closed inspector, chrome, and slot frame
    /// helpers as the live `card_view` path.
    fn build_retained_terminal_card(
        &self,
        id: CardId,
        focused: bool,
        show_resize_splitter: bool,
        slots_shown: bool,
    ) -> Element<'static, Message> {
        #[cfg(test)]
        TERMINAL_PANE_BUILDS.with(|builds| builds.set(builds.get() + 1));

        let card = self.card_state(id);
        let attention =
            self.sidebar_state.has_card_update(id) && (!focused || self.hover_focused(id));
        let chrome = self.card_chrome.get(&id);
        let inspector = card.is_some() && self.pane_has_inspector(id);
        let card_focused =
            focused && self.refresh_ui.focused && !self.pane_content_inputs_blocked(id);
        let Some(CardRuntime::Terminal(handle)) = self.cards.get(&id) else {
            unreachable!("retained terminal builder only runs for CardRuntime::Terminal");
        };

        let content = self.terminal_content_view(id, handle, card, chrome, card_focused);
        let closing_terminal =
            self.closed_terminal_cards.contains(&id) || self.terminal_close_pending(id);
        let pane_offers_actions = self.terminal_retry_pending(id);

        let mut rows: Vec<Element<'static, Message>> = Vec::with_capacity(2);
        rows.push(content);
        if let Some(footer) = self.terminal_footer_view(id, closing_terminal, pane_offers_actions) {
            rows.push(footer);
        }

        let surface: Element<'static, Message> =
            widget::container(widget::column::with_children(rows).height(Length::Fill))
                .width(Length::Fill)
                .height(Length::Fill)
                .into();
        let surface = if inspector {
            self.with_closed_pane_inspector(id, surface, false)
        } else {
            surface
        };
        let pane =
            self.wrap_card_chrome(id, card, chrome, attention, show_resize_splitter, surface);
        if slots_shown {
            self.slot_frame(id, pane)
        } else {
            pane
        }
    }

    pub(super) fn workspace_card_element(
        &self,
        id: CardId,
        focused: bool,
        env: GlobalPaneEnv,
    ) -> CardElement<'_, Message> {
        let tracing = crate::performance::ui_trace::enabled();
        let label = if tracing {
            self.card_trace_label(id)
        } else {
            ""
        };
        let _part = tracing.then(|| {
            crate::performance::ui_trace::part(crate::performance::ui_trace::Phase::View, label)
        });

        let element = if let Some(CardRuntime::Terminal(handle)) = self.cards.get(&id)
            && self.saved_terminal_view(id).is_none()
        {
            if self.pane_inspector_layout(id).is_none() {
                let fingerprint = self.terminal_pane_fingerprint(id, focused, env, handle);
                CardElement::retained(fingerprint, move || {
                    self.build_retained_terminal_card(
                        id,
                        focused,
                        env.has_multiple_panes,
                        env.slots_shown,
                    )
                })
            } else {
                // While the inspector is open, its source-control commit editor
                // borrows frame-scoped state, so we run in `RetainedSubtree::live`
                // mode with the exact same `Tree` tag to avoid remounting the
                // terminal when toggling the inspector.
                let pane = self.card_view(id, focused, env.has_multiple_panes);
                let pane = if env.slots_shown {
                    self.slot_frame(id, pane)
                } else {
                    pane
                };
                CardElement::Live(cagents_ui_kit::retained_subtree::live::<u64, Message>(pane))
            }
        } else {
            let pane = self.card_view(id, focused, env.has_multiple_panes);
            let pane = if env.slots_shown {
                self.slot_frame(id, pane)
            } else {
                pane
            };
            CardElement::Live(pane)
        };

        if tracing {
            element.traced(label)
        } else {
            element
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{CardWidth, WorkspaceCard};
    use cosmic::iced::advanced::{layout, mouse, widget::Tree};
    use cosmic::iced::{Size, Vector};

    fn terminal_app_fixture() -> (Cagents, CardId, CardId) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let dir = std::path::PathBuf::from("/tmp/cagents-retained-terminal-test");
        let first = CardId::new();
        let second = CardId::new();
        for (index, id) in [first, second].into_iter().enumerate() {
            let terminal_id = TerminalId::new();
            let launch =
                crate::model::LaunchRecipe::shell(dir.clone()).expect("shell launch recipe");
            let session = TerminalSession {
                id: terminal_id,
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                    recipe: launch.clone(),
                    last_exit: None,
                },
                launch,
                transcript_path: None,
                resume_hint: None,
            };
            let title = format!("Shell {}", index + 1);
            Arc::make_mut(&mut app.durable).cards.push(CardState {
                id,
                generation: 0,
                title: title.clone(),
                width_fraction: 0.5,
                kind: CardKind::Terminal(session),
                existence: crate::model::Existence::Open,
            });
            app.workspace
                .add_card(
                    WorkspaceCard::new(id, title, CardWidth::Fraction(0.5)).unwrap(),
                    index,
                    index == 0,
                )
                .unwrap();
            let surface = super::super::tests::unconnected_surface(&dir, terminal_id);
            app.cards.insert(id, CardRuntime::Terminal(surface));
        }
        app.workspace.resize_viewport(1200.0);
        app.index_cards();
        let _ = app.sync_chrome();
        app.sync_pane_inspectors();
        (app, first, second)
    }

    fn build_strip<'a>(app: &'a Cagents) -> Element<'a, Message> {
        let has_multiple = app.workspace.shown().nth(1).is_some();
        let env = app.global_pane_env(has_multiple);
        let generation = app.workspace_view_generation;
        workspace_widget::view(
            &app.workspace,
            &app.settings.keyboard_shortcuts,
            app.focused_pane(),
            app.settings.focus_follows_mouse,
            &app.input_trace,
            app.workspace.viewport_width(),
            app.workspace_scroll_id.clone(),
            move |context| app.workspace_card_element(context.id, context.focused, env),
            |id| {
                app.card_chrome.get(&id).map_or_else(
                    || workspace_widget::card_widget_id(id),
                    |chrome| chrome.container_id.clone(),
                )
            },
            workspace_widget::Events {
                viewport: move |event| Message::Viewport { generation, event },
                reads_on_scroll: |id| app.reads_on_scroll(id),
                rests_on: app.rest_wanted(),
                withheld: app.withheld_shortcuts(),
            },
        )
    }

    #[test]
    fn terminal_pane_retains_across_unrelated_updates_and_invalidates_on_state_changes() {
        let (mut app, first, second) = terminal_app_fixture();
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(Size::new(1200.0, 800.0), Size::new(1200.0, 800.0));

        let step = |app: &Cagents, tree: &mut Tree| {
            let mut element = build_strip(app);
            tree.diff(element.as_widget_mut());
            let _ = element.as_widget_mut().layout(tree, &renderer, &limits);
        };

        let start = terminal_pane_builds();
        let mut tree = {
            let mut element = build_strip(&app);
            let mut tree = Tree::new(&element);
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            tree
        };
        assert_eq!(
            terminal_pane_builds() - start,
            2,
            "initial mount builds both terminal panes once"
        );

        // Unrelated window updates (e.g. sidebar notice or repeated view frames)
        // must cause ZERO terminal pane rebuilds.
        for _ in 0..4 {
            app.status = Some(TransientNotice::success("unrelated window activity"));
            step(&app, &mut tree);
        }
        assert_eq!(
            terminal_pane_builds() - start,
            2,
            "unchanged terminal panes must not rebuild across unrelated frames"
        );

        // Changing focus invalidates both panes (first loses focus, second gains).
        let before = terminal_pane_builds();
        app.workspace.focus(second).unwrap();
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 2);

        // Opening terminal find bar on `second` rebuilds ONLY `second`, not `first`.
        let before = terminal_pane_builds();
        let _ = app.handle_terminal_find(terminal_ui::Action::Open(second));
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 1);

        // Typing into find query on `second` rebuilds ONLY `second`.
        let before = terminal_pane_builds();
        let _ = app.handle_terminal_find(terminal_ui::Action::Query(second, "needle".into()));
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 1);

        // Changing terminal font size invalidates both terminal panes.
        let before = terminal_pane_builds();
        app.settings.terminal_font_size += 2.0;
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 2);

        // Changing app theme invalidates both terminal panes.
        let before = terminal_pane_builds();
        app.settings.app_theme = crate::settings::AppTheme::Nord;
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 2);

        // Growing `first` past the viewport boundary shifts `second` off the
        // viewport edge (changing its trailing inspector-toggle gap), so the
        // first resize rebuilds both; a subsequent resize of `first` once
        // `second` is already off-edge rebuilds ONLY `first`.
        let before = terminal_pane_builds();
        let _ = app
            .workspace
            .set_card_width(first, CardWidth::Fraction(0.6));
        step(&app, &mut tree);
        assert!(terminal_pane_builds() - before >= 1);

        let before = terminal_pane_builds();
        let _ = app
            .workspace
            .set_card_width(first, CardWidth::Fraction(0.65));
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 1);

        // Marking attention on unfocused `first` invalidates ONLY `first`.
        let before = terminal_pane_builds();
        app.sidebar_state
            .restore_unread_updates(std::collections::BTreeMap::from([(first, None)]));
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 1);

        // Opening and closing the inspector on `second` transitions cleanly
        // through `Retained -> Live -> Retained` without panicking or losing
        // tree identity, and returns to 0 rebuilds once closed and settled.
        app.open_pane_inspector_now(second);
        step(&app, &mut tree);

        let _ = app.set_pane_inspector_open(second, false);
        app.settle_pane_inspectors();
        let before = terminal_pane_builds();
        step(&app, &mut tree);
        assert_eq!(
            terminal_pane_builds() - before,
            1,
            "closing inspector rebuilds the pane back into retained mode once"
        );
        let after_close = terminal_pane_builds();
        step(&app, &mut tree);
        assert_eq!(
            terminal_pane_builds(),
            after_close,
            "steady state after closing inspector retains with 0 rebuilds"
        );
    }

    #[test]
    fn retained_terminal_pane_matches_live_layout_and_a11y() {
        let (app, first, _) = terminal_app_fixture();
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(Size::new(600.0, 800.0), Size::new(600.0, 800.0));
        let env = app.global_pane_env(true);

        let mut retained = app.workspace_card_element(first, true, env).into_element();
        let mut live = app.card_view(first, true, true);
        let mut retained_tree = Tree::new(&retained);
        let mut live_tree = Tree::new(&live);

        let retained_node = retained
            .as_widget_mut()
            .layout(&mut retained_tree, &renderer, &limits);
        let live_node = live
            .as_widget_mut()
            .layout(&mut live_tree, &renderer, &limits);
        assert_eq!(retained_node.bounds(), live_node.bounds());

        let r_a11y = retained.as_widget().a11y_nodes(
            layout::Layout::new(&retained_node).with_virtual_offset(Vector::ZERO),
            &retained_tree,
            mouse::Cursor::Unavailable,
        );
        let l_a11y = live.as_widget().a11y_nodes(
            layout::Layout::new(&live_node).with_virtual_offset(Vector::ZERO),
            &live_tree,
            mouse::Cursor::Unavailable,
        );
        let summary = |tree: &iced_accessibility::A11yTree| -> Vec<_> {
            tree.root()
                .iter()
                .chain(tree.children())
                .map(|n| {
                    (
                        n.node().role(),
                        n.node().label().map(str::to_owned),
                        n.node().bounds(),
                    )
                })
                .collect()
        };
        assert_eq!(summary(&r_a11y), summary(&l_a11y));
    }

    #[test]
    fn ended_terminal_footer_invalidates_on_transcript_probe_and_diagnostic_changes() {
        let (mut app, first, _) = terminal_app_fixture();
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(Size::new(1200.0, 800.0), Size::new(1200.0, 800.0));

        // Transition `first` to an ended terminal while keeping its final screen
        // (`CardRuntime::Terminal`) mounted.
        let ended_session = {
            let CardKind::Terminal(session) = &mut app.card_state_mut(first).unwrap().kind else {
                unreachable!()
            };
            session.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: Some(crate::model::TerminalExit {
                    code: Some(1),
                    signal: None,
                    occurred_at_unix_ms: 1_700_000_000_000,
                }),
            };
            session.clone()
        };

        let a11y_labels = |element: &Element<'_, Message>, tree: &Tree, node: &layout::Node| {
            let a11y = element.as_widget().a11y_nodes(
                layout::Layout::new(node).with_virtual_offset(Vector::ZERO),
                tree,
                mouse::Cursor::Unavailable,
            );
            a11y.root()
                .iter()
                .chain(a11y.children())
                .filter_map(|n| n.node().label().map(str::to_owned))
                .collect::<Vec<_>>()
        };

        let mut tree = {
            let mut element = build_strip(&app);
            let mut tree = Tree::new(&element);
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            tree
        };

        // Start an async transcript probe -> footer must rebuild to show
        // "Checking transcript…".
        let before = terminal_pane_builds();
        let op1 = app.seed_pending_transcript_probe_for_test(first, &ended_session);
        let labels = {
            let mut element = build_strip(&app);
            tree.diff(element.as_widget_mut());
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            a11y_labels(&element, &tree, &node)
        };
        assert_eq!(terminal_pane_builds() - before, 1);
        assert!(
            labels.iter().any(|label| label == "Checking transcript…"),
            "pending probe must render 'Checking transcript…', got {labels:?}"
        );

        // Probe finishes `pending -> available`: fingerprint must invalidate
        // and footer must transition to "Open transcript folder".
        let before = terminal_pane_builds();
        drop(
            app.update_terminal_failure(super::terminal_failure::Action::Probed {
                card: first,
                operation: op1,
                available: true,
            }),
        );
        let labels = {
            let mut element = build_strip(&app);
            tree.diff(element.as_widget_mut());
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            a11y_labels(&element, &tree, &node)
        };
        assert_eq!(
            terminal_pane_builds() - before,
            1,
            "probe pending -> available must invalidate ended terminal fingerprint"
        );
        assert!(
            labels.iter().any(|label| label == "Open transcript folder"),
            "available probe must render 'Open transcript folder', got {labels:?}"
        );

        // Re-enter pending probe and transition `pending -> unavailable`.
        let before = terminal_pane_builds();
        let op2 = app.seed_pending_transcript_probe_for_test(first, &ended_session);
        {
            let mut element = build_strip(&app);
            tree.diff(element.as_widget_mut());
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(terminal_pane_builds() - before, 1);

        let before = terminal_pane_builds();
        drop(
            app.update_terminal_failure(super::terminal_failure::Action::Probed {
                card: first,
                operation: op2,
                available: false,
            }),
        );
        let labels = {
            let mut element = build_strip(&app);
            tree.diff(element.as_widget_mut());
            let node = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
            a11y_labels(&element, &tree, &node)
        };
        assert_eq!(
            terminal_pane_builds() - before,
            1,
            "probe pending -> unavailable must invalidate ended terminal fingerprint"
        );
        assert!(
            labels.iter().any(|label| label == "Transcript unavailable"),
            "unavailable probe must render 'Transcript unavailable', got {labels:?}"
        );

        // Changing `diagnostic_intent` (launch arguments embedded in
        // `TerminalSource` without altering program, cwd, or exit status) must
        // invalidate the ended terminal fingerprint.
        let before = terminal_pane_builds();
        {
            let CardKind::Terminal(session) = &mut app.card_state_mut(first).unwrap().kind else {
                unreachable!()
            };
            session.launch.arguments.push("--diagnostic-check".into());
        }
        {
            let mut element = build_strip(&app);
            tree.diff(element.as_widget_mut());
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            terminal_pane_builds() - before,
            1,
            "diagnostic_intent / TerminalSource change must invalidate ended terminal fingerprint"
        );

        // Changing a Custom terminal palette color must invalidate both panes.
        let mut palette = crate::terminal::TerminalTheme::Dark.palette();
        app.settings.terminal_theme = crate::terminal::TerminalTheme::Custom(palette);
        {
            let mut element = build_strip(&app);
            tree.diff(element.as_widget_mut());
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        }
        let before = terminal_pane_builds();
        palette.foreground = crate::terminal::ThemeColor::from_rgb(0x12, 0x34, 0x56);
        app.settings.terminal_theme = crate::terminal::TerminalTheme::Custom(palette);
        {
            let mut element = build_strip(&app);
            tree.diff(element.as_widget_mut());
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        }
        assert_eq!(
            terminal_pane_builds() - before,
            2,
            "changing Custom TerminalPalette contents must invalidate terminal panes"
        );
    }
}
