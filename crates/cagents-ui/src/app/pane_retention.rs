//! Pane-level retention for workspace cards.
//!
//! Builds an owned, `PartialEq` [`GlobalPaneEnv`] once per `Cagents::view()`
//! (shared via `Rc`) and per-pane [`TerminalPaneProps`] passed to
//! [`CardElement::retained_pure`] with a pure function pointer
//! `fn(&TerminalPaneProps) -> Element<'static, Message>`. Because the builder
//! cannot capture `&Cagents` or any state outside `TerminalPaneProps`, the
//! compiler enforces that every value read during pane construction
//! participates in invalidation.

use std::path::PathBuf;
use std::rc::Rc;

use super::*;
use crate::workspace_widget::CardElement;
use cagents_ui_kit::pane_frame::{Tiling, pane_frame};

#[cfg(test)]
thread_local! {
    /// How many times a retained terminal pane's pure builder ran.
    static TERMINAL_PANE_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn terminal_pane_builds() -> usize {
    TERMINAL_PANE_BUILDS.with(std::cell::Cell::get)
}

/// Bitwise-comparable `f32` prop (NaN-safe `Eq`, matching `f32::to_bits`).
#[derive(Clone, Copy, Debug)]
pub(super) struct FloatBits(pub(super) f32);

impl PartialEq for FloatBits {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for FloatBits {}

/// Owned `TerminalSurface` handle compared by identity without locking.
#[derive(Clone)]
pub(super) struct TerminalSurfaceProp(pub(super) TerminalSurface);

impl PartialEq for TerminalSurfaceProp {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_surface(&other.0)
    }
}

impl Eq for TerminalSurfaceProp {}

/// Owned `ReviewInputBarrier` compared by allocation identity without locking.
#[derive(Clone)]
pub(super) struct ReviewBarrierProp(pub(super) cagents_ui_terminal::ReviewInputBarrier);

impl PartialEq for ReviewBarrierProp {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_barrier(&other.0)
    }
}

impl Eq for ReviewBarrierProp {}

/// Global window/app view environment constructed once per `Cagents::view()`
/// and shared across retained panes via `Rc`.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct GlobalPaneEnv {
    // Visual environment fields read implicitly by iced/cosmic styling during
    // layout/draw; keeping them on `GlobalPaneEnv` ensures theme changes
    // invalidate cached retained layouts.
    app_theme: settings::AppTheme,
    system_is_dark: bool,
    system_is_high_contrast: bool,
    terminal_theme: crate::terminal::TerminalTheme,
    terminal_minimum_contrast: crate::terminal::TerminalMinimumContrast,
    // Shared props read directly by the pure terminal pane builder.
    surface_scale: FloatBits,
    modal_open: bool,
    pub(super) slots_shown: bool,
    pub(super) has_multiple_panes: bool,
    inspector_toggle_shortcut: Option<String>,
    review_input: ReviewBarrierProp,
    any_terminal_in_review: bool,
    terminal_review_revision: u64,
    is_remote: bool,
    terminal_font_size: FloatBits,
    terminal_font_family: String,
    terminal_line_height: FloatBits,
    terminal_padding: FloatBits,
    terminal_scroll_size: usize,
    terminal_scroll_speed: FloatBits,
    terminal_scroll_on_input: bool,
    terminal_cursor_style: settings::TerminalCursorStyle,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TerminalContentProps {
    pub(super) id: CardId,
    pub(super) surface: TerminalSurfaceProp,
    pub(super) accessible_title: String,
    pub(super) focus_id: widget::Id,
    /// Present only when the popover close target differs from `focus_id`
    /// (for example while an overlay inspector is open in live `card_view`).
    pub(super) keyboard_focus_override: Option<widget::Id>,
    pub(super) card_focused: bool,
    pub(super) in_review: bool,
    pub(super) width_settled: bool,
    pub(super) working_directory: PathBuf,
    pub(super) read_only: bool,
    pub(super) relaunch_on_submit: bool,
    pub(super) accepts_file_drop: bool,
    pub(super) selection_reset: u64,
    pub(super) select_all_request: u64,
    pub(super) find: Option<terminal_ui::TerminalFindProps>,
    /// Trailing clearance for the active terminal Find bar so its right-edge
    /// controls stay clear of the pane's corner controls (`0.0` without one).
    pub(super) find_bar_clearance_bits: u32,
    pub(super) context_menu: Option<terminal_ui::TerminalContextMenuProps>,
    pub(super) save_notice: Option<terminal_save::TerminalSaveNoticeProps>,
    pub(super) automation_requests: Vec<automation_approval::AutomationRequestProps>,
    pub(super) switch_pending: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum TerminalFooterProps {
    Ended(Box<terminal_end_ui::EndedTerminalFooterProps>),
    /// The program ended and something it started still runs: the sentence
    /// saying so, and whether closing the pane asks before stopping that.
    LeftRunning {
        headline: String,
        close_asks: bool,
    },
    /// Preformatted local timestamp caption (`"Last scheduled run at …"`) so
    /// the pure builder never reads `TimeZone::system()`.
    LastScheduled(String),
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum CardEdgeProps {
    Splitter {
        id: widget::Id,
        label: String,
        width: FloatBits,
        minimum: FloatBits,
        maximum: FloatBits,
        default_width: FloatBits,
        disabled: bool,
    },
    Rule,
    None,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct CardChromeProps {
    pub(super) edge: CardEdgeProps,
    pub(super) tiling: Option<Tiling>,
    /// Whether the window ends at the pane's edge. Its own resize border
    /// takes the gap there, so the pane is resized from its outline instead.
    pub(super) at_window_edge: bool,
    /// Whether the outline marks the pane as the active one.
    pub(super) active: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TerminalPaneProps {
    env: Rc<GlobalPaneEnv>,
    content: TerminalContentProps,
    footer: Option<TerminalFooterProps>,
    closed_inspector: Option<pane_inspector::ClosedInspectorProps>,
    chrome: CardChromeProps,
    slot_corner: Option<slots::SlotCornerProps>,
}

/// Pure terminal body builder shared by both retained panes and live
/// inspector-open `card_view`.
pub(super) fn build_terminal_content(
    props: &TerminalContentProps,
    env: &GlobalPaneEnv,
) -> Element<'static, Message> {
    let id = props.id;
    let handle = &props.surface.0;
    let terminal_id = handle.terminal_id();
    let drop_target = handle.clone();
    let mut heads = Vec::new();
    if let Some(notice) = &props.save_notice {
        heads.push(terminal_save::terminal_save_notice_view(
            id, notice, None, None,
        ));
    }
    if let Some(find) = &props.find {
        let strip = terminal_ui::terminal_find_strip_view(id, find);
        let clearance = f32::from_bits(props.find_bar_clearance_bits);
        heads.push(if clearance > 0.0 {
            widget::container(strip)
                .padding(Padding::ZERO.right(clearance))
                .width(Length::Fill)
                .into()
        } else {
            strip
        });
    }
    // What the agent in this terminal asked the person for
    // outside the terminal, such as scheduled work, heads it.
    if let Some(requests) =
        automation_approval::automation_request_heads_view(&props.automation_requests)
    {
        heads.push(requests);
    }
    let top_inset = 0.0;
    let terminal = crate::file_drop::target(
        TerminalWidget::new(handle.clone())
            .review_boundary(
                env.review_input.0.clone(),
                env.any_terminal_in_review,
                props.in_review,
                env.terminal_review_revision,
                move |active| Message::TerminalReviewMode {
                    card: id,
                    terminal: terminal_id,
                    active,
                },
            )
            .accessible_name(format!("Terminal {}", props.accessible_title))
            .selection_reset(props.selection_reset)
            .select_all_request(props.select_all_request)
            .width_settled(props.width_settled)
            .on_context(move |point, selection, link| {
                Message::TerminalFind(terminal_ui::Action::Context(id, point, selection, link))
            })
            .on_paste(move |text| Message::TerminalFind(terminal_ui::Action::Paste(id, text)))
            // A device's program can't read this computer's
            // clipboard for an image on Ctrl+V; a local one can.
            .on_clipboard_paste(env.is_remote, move |request| {
                Message::TerminalTransfer(terminal_transfer::Action::Requested(id, request))
            })
            .on_copy(move |range| terminal_ui::copy_selection(id, range))
            .on_select(move |range| Message::TerminalFind(terminal_ui::Action::Selected(id, range)))
            .find_matches(
                props
                    .find
                    .as_ref()
                    .map(|find| (find.matches.0.clone(), find.selected)),
            )
            .working_directory(props.working_directory.clone())
            .read_only(props.read_only)
            .on_read_only_submit(
                props
                    .relaunch_on_submit
                    .then_some(Message::RelaunchFromEndedScreen(id)),
            )
            .id(props.focus_id.clone())
            .font_size(env.terminal_font_size.0)
            .font_family(&env.terminal_font_family)
            .line_height(env.terminal_line_height.0)
            .padding(env.terminal_padding.0)
            .top_inset(top_inset)
            .scroll_size(env.terminal_scroll_size)
            .scroll_speed(env.terminal_scroll_speed.0)
            .scroll_on_input(env.terminal_scroll_on_input)
            .cursor_style(env.terminal_cursor_style)
            .scale_factor(env.surface_scale.0)
            .model_focused(
                props.card_focused && !props.find.as_ref().is_some_and(|find| find.focused),
            )
            .on_shortcut(move |event| {
                // A key that closed what covered the terminal, pressed twice,
                // isn't for the program in it, nor is one meant for a dialog
                // that closed by itself.
                if crate::interaction::answer_key_rests(&event) {
                    return Some(Message::ChatUi(chat_ui::Action::RequestKeyIgnored));
                }
                let keyboard::Event::KeyPressed {
                    key,
                    physical_key,
                    modifiers,
                    ..
                } = event
                else {
                    return None;
                };
                crate::interaction::font_zoom_chord(&key, physical_key, modifiers).map(|delta| {
                    Message::ZoomFont {
                        card: id,
                        delta,
                        editor: false,
                    }
                })
            })
            .on_focus(Message::PaneWidgetFocused(id))
            .on_open_link(move |url, gesture| Message::OpenLink(id, url, gesture))
            .on_command_error(move |command, error| Message::TerminalError {
                card: id,
                request: match command {
                    cagents_ui_terminal::TerminalWidgetCommand::Input => TerminalRequest::Input,
                    cagents_ui_terminal::TerminalWidgetCommand::Paste => TerminalRequest::Paste,
                    cagents_ui_terminal::TerminalWidgetCommand::Scroll => TerminalRequest::Scroll,
                    cagents_ui_terminal::TerminalWidgetCommand::Resize => TerminalRequest::Resize,
                },
                error,
            }),
        ("terminal", id),
        // A dialog over the workspace owns the pointer as well as the
        // keyboard, so a drop aimed through it is refused rather than
        // typed into a shell the reader cannot see.
        props.accepts_file_drop,
        // The terminal widget sends keys directly, possibly before
        // the app handles the messages from this event batch.
        move |payload| match drop_target.reserve_input() {
            Ok(input) => Message::TerminalDropped {
                card: id,
                payload,
                input,
            },
            Err(error) => Message::TerminalError {
                card: id,
                request: TerminalRequest::Drop,
                error,
            },
        },
    );
    let terminal = crate::ui_controls::popover_menu(
        terminal,
        props
            .context_menu
            .as_ref()
            .map(|context| terminal_ui::terminal_menu_view(id, context)),
        widget::popover::Position::Point(props.context_menu.as_ref().map_or(
            iced::Point::ORIGIN,
            terminal_ui::TerminalContextMenuProps::point,
        )),
        // A right click opens it on the terminal, which keeps the
        // keyboard after Escape.
        crate::ui_controls::Close::new(
            Message::TerminalFind(terminal_ui::Action::CloseContext(id)),
            props
                .keyboard_focus_override
                .as_ref()
                .unwrap_or(&props.focus_id)
                .clone(),
            move |opener| Message::TerminalFind(terminal_ui::Action::DismissContext(id, opener)),
        ),
    );
    // The heads share one place, so their coming and going does
    // not move the terminal to another place in the tree, which
    // would reset its widget state.
    let mut content = vec![
        widget::container(widget::column::with_children(heads))
            .width(Length::Fill)
            .into(),
    ];
    // Laid over the terminal rather than above it, so waiting
    // does not resize the agent that is still running in it. The
    // stack is there either way, so the terminal's widget keeps
    // its state as the progress comes and goes.
    content.push(
        iced::widget::stack![terminal]
            .extend(
                props
                    .switch_pending
                    .then(chat_ui::terminal_switch_progress_view),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
    );
    widget::column::with_children(content)
        .height(Length::Fill)
        .into()
}

/// Pure terminal footer builder shared by retained panes and live `card_view`.
pub(super) fn build_terminal_footer(
    id: CardId,
    props: &TerminalFooterProps,
) -> Element<'static, Message> {
    match props {
        TerminalFooterProps::Ended(ended) => terminal_end_ui::ended_terminal_footer_view(id, ended),
        TerminalFooterProps::LeftRunning {
            headline,
            close_asks,
        } => terminal_end_ui::left_running_footer_view(headline.clone(), *close_asks),
        TerminalFooterProps::LastScheduled(caption) => {
            widget::container(design::caption(caption.clone()))
                .padding([space::XXS, space::S])
                .into()
        }
    }
}

/// Pure outer card chrome wrapper shared by retained panes and live `card_view`.
pub(super) fn wrap_card_chrome_view<'a>(
    id: CardId,
    props: &CardChromeProps,
    surface: Element<'a, Message>,
) -> Element<'a, Message> {
    let pane = pane_frame(surface, props.tiling, props.active);
    let gap = props.tiling.map_or(0.0, |tiling| tiling.gap());
    let handle = if props.at_window_edge {
        gap
    } else {
        ((gap - crate::splitter::WIDTH) / 2.0).max(0.0)
    };
    let edge: Element<'a, Message> = match &props.edge {
        CardEdgeProps::Splitter {
            id: resize_id,
            label,
            width,
            minimum,
            maximum,
            default_width,
            disabled,
        } => {
            let splitter = Splitter::new(
                resize_id.clone(),
                std::borrow::Cow::Owned(label.clone()),
                width.0,
                minimum.0,
                maximum.0,
                SplitterEdge::Trailing,
                *disabled,
                move |width| Message::ResizeCard { card: id, width },
                move || Message::ResizeCardFinished(id),
            )
            .default_width(default_width.0)
            .across(if props.at_window_edge { 0.0 } else { gap });
            // A gap or an outline already tells the panes apart.
            match props.tiling {
                Some(tiling) if tiling.taken_width() > 0.0 => splitter.quiet().into(),
                _ => splitter.into(),
            }
        }
        CardEdgeProps::Rule if gap > 0.0 => iced::widget::Space::new().into(),
        CardEdgeProps::Rule => widget::container(crate::design::vertical_rule())
            .center_x(Length::Fixed(crate::splitter::WIDTH))
            .height(Length::Fill)
            .into(),
        CardEdgeProps::None => iced::widget::Space::new().into(),
    };
    crate::interaction::layer(
        pane,
        widget::container(edge)
            .padding(Padding::ZERO.right(handle))
            .align_x(Alignment::End)
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
    )
}

/// Compiler-enforced pure builder for a retained terminal pane.
fn build_terminal_pane(props: &TerminalPaneProps) -> Element<'static, Message> {
    #[cfg(test)]
    TERMINAL_PANE_BUILDS.with(|builds| builds.set(builds.get() + 1));

    let id = props.content.id;
    let env = &props.env;
    let content = build_terminal_content(&props.content, env);

    let mut rows: Vec<Element<'static, Message>> = Vec::with_capacity(2);
    rows.push(content);
    if let Some(footer) = &props.footer {
        rows.push(build_terminal_footer(id, footer));
    }

    let surface: Element<'static, Message> =
        widget::container(widget::column::with_children(rows).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
    let surface = match &props.closed_inspector {
        Some(inspector) => pane_inspector::with_closed_pane_inspector_view(
            id,
            surface,
            inspector,
            props.slot_corner.as_ref(),
            env.inspector_toggle_shortcut.as_deref(),
            env.modal_open,
        ),
        None => match &props.slot_corner {
            Some(slot) => {
                let fade = crate::ui_controls::Fade::new();
                pane_inspector::pane_corner_actions(
                    id,
                    surface,
                    Some(slot),
                    None,
                    fade,
                    env.modal_open,
                    Padding::ZERO
                        .top(pane_inspector::TOGGLE_INSET)
                        .right(pane_inspector::CORNER_INSET),
                    pane_inspector::CORNER_TRIGGER_BAND,
                    false,
                    false,
                )
            }
            None => surface,
        },
    };
    let surface = match &props.slot_corner {
        Some(slot) => slots::slot_target_fill_view(slot.picker_target, surface),
        None => surface,
    };
    wrap_card_chrome_view(id, &props.chrome, surface)
}

/// The sides of the strip of panes that end at a banner. A banner comes
/// between the panes and the bar on that side, and leaves no room of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct StripMeets {
    pub(super) above: bool,
    pub(super) below: bool,
}

/// A banner that comes and goes, in the place it always has, so that its coming
/// and going does not shift the widget state of what it stands beside.
pub(super) fn in_place(banner: Option<Element<'_, Message>>) -> Element<'_, Message> {
    banner.unwrap_or_else(|| iced::widget::Space::new().height(Length::Shrink).into())
}

impl Cagents {
    /// How the strip's panes are tiled, or `None` while one alone fills it.
    pub(super) fn pane_tiling(&self) -> Option<Tiling> {
        self.workspace.shown().nth(1)?;
        Some(Tiling {
            gap: self.settings.pane_gap,
            radius: self.settings.pane_corner_radius,
            outline: self.settings.pane_outline_width,
        })
    }

    /// The room around the strip of panes. Panes side by side are a gap from
    /// each other, from the window's bare edges and from a banner above or
    /// below them. The title bar, the sidebar and the status bar leave room
    /// around what they hold, the same on either side of it, so panes meet
    /// them without adding to it. Each slot of the strip ends in its gap, and a
    /// gap narrower than the window's resize border leaves the last pane's own
    /// resize handle outside that border. A pane alone reaches the window's
    /// edge, its scrollbar against it: the border leaves a scroller its press.
    /// Only above the window's own rounded corner, with nothing below to hold
    /// it, does the pane end short.
    pub(super) fn strip_padding(&self, tiling: Option<Tiling>, meets: StripMeets) -> Padding {
        let inset = self.trailing_edge_inset();
        let alone = || {
            let rounded = self.strip_ends_in_window_corner(meets);
            Padding::ZERO.bottom(if rounded { inset } else { 0.0 })
        };
        tiling.map_or_else(alone, |tiling| {
            let gap = tiling.gap();
            let ends_bare = meets.below || !self.settings.show_status_bar;
            Padding {
                top: if meets.above { gap } else { 0.0 },
                right: (inset - gap).max(0.0),
                bottom: if ends_bare { gap } else { 0.0 },
                ..Padding::ZERO
            }
        })
    }

    /// Whether the strip's ground ends in the window's own rounded corner,
    /// with neither the status bar nor a banner beneath it.
    pub(super) fn strip_ends_in_window_corner(&self, meets: StripMeets) -> bool {
        !self.settings.show_status_bar && !meets.below && !self.window_corners_sharp()
    }

    /// How wide the strip is with one pane in it, or 0 before it is laid out:
    /// what the title bar above it measures by, so that its tools stay put as
    /// a second pane brings its gaps.
    pub(super) fn untiled_strip_width(&self) -> f32 {
        let width = self.workspace.viewport_width();
        if width <= 0.0 {
            return width;
        }
        let padding = self.strip_padding(self.pane_tiling(), StripMeets::default());
        width + padding.left + padding.right - self.trailing_edge_inset()
    }

    /// What a browser pane leaves free at its trailing edge: the window's
    /// resize border, which would take the presses a page means for its own
    /// scrollbar. The pane's inspector, where it is docked, lies there
    /// instead.
    pub(super) fn browser_trailing_inset(&self, card: CardId) -> f32 {
        if self.pane_tiling().is_some() {
            // Its slot's gap and the strip's padding keep it clear.
            return 0.0;
        }
        let docked = match self.pane_inspector_layout(card) {
            Some(crate::design::InspectorLayout::Docked) => {
                self.pane_inspector_width(card) * self.pane_inspector_progress(card)
            }
            _ => 0.0,
        };
        (self.trailing_edge_inset() - docked).max(0.0)
    }

    /// The pane's own corners, for a page whose surface lies above them.
    #[cfg(target_os = "linux")]
    pub(super) fn page_corner_style(&self, focused: bool) -> Option<crate::browser::CornerStyle> {
        let tiling = self.pane_tiling()?;
        let theme = self.core.system_theme();
        Some(crate::browser::CornerStyle {
            radius: tiling.content_radius(),
            outline: f32::from(tiling.outline),
            edge: crate::design::pane_edge(theme, focused && self.settings.pane_highlight_active),
            ground: crate::design::chrome(theme),
        })
    }

    /// The width `card`'s content is drawn at now, its slot's animation
    /// included.
    pub(super) fn presented_pane_width(&self, card: CardId) -> f32 {
        let slot = self
            .workspace
            .presentation_geometry()
            .card(card)
            .map_or(self.workspace.viewport_width(), |card| card.width());
        let taken = self.pane_tiling().map_or(0.0, Tiling::taken_width);
        (slot - taken).max(0.0)
    }

    pub(super) fn global_pane_env(&self, has_multiple_panes: bool) -> Rc<GlobalPaneEnv> {
        let system = self.core.system_theme().cosmic();
        Rc::new(GlobalPaneEnv {
            app_theme: self.settings.app_theme,
            system_is_dark: system.is_dark,
            system_is_high_contrast: system.is_high_contrast,
            terminal_theme: self.settings.terminal_theme,
            terminal_minimum_contrast: self.settings.terminal_minimum_contrast,
            surface_scale: FloatBits(effective_surface_scale(
                self.window_geometry.scale_factor,
                self.settings.ui_scale,
            )),
            modal_open: self.modal_is_open(),
            slots_shown: self.slots_shown(),
            has_multiple_panes,
            inspector_toggle_shortcut: self.pane_inspector_toggle_shortcut(),
            review_input: ReviewBarrierProp(self.terminal_ui.review_input.clone()),
            any_terminal_in_review: self.terminal_ui.review_card.is_some(),
            terminal_review_revision: self.terminal_ui.review_revision,
            is_remote: crate::device::is_remote(),
            terminal_font_size: FloatBits(self.settings.terminal_font_size),
            terminal_font_family: self.settings.terminal_font_family.clone(),
            terminal_line_height: FloatBits(self.settings.terminal_line_height),
            terminal_padding: FloatBits(self.settings.terminal_padding),
            terminal_scroll_size: self.settings.terminal_scroll_size,
            terminal_scroll_speed: FloatBits(self.settings.terminal_scroll_speed),
            terminal_scroll_on_input: self.settings.terminal_scroll_on_input,
            terminal_cursor_style: self.settings.terminal_cursor_style,
        })
    }

    pub(super) fn card_chrome_props(
        &self,
        id: CardId,
        card: Option<&CardState>,
        chrome: Option<&CardChrome>,
        focused: bool,
        show_resize_splitter: bool,
        default_splitter_width: FloatBits,
    ) -> CardChromeProps {
        let edge = if card.is_some() {
            if show_resize_splitter {
                let limits = self.workspace.card_resize_limits(id);
                let width = self
                    .workspace
                    .geometry()
                    .card(id)
                    .map_or(limits.minimum, |card| card.width());
                let label = match chrome {
                    Some(chrome) => chrome.resize_name.clone(),
                    None => card.map_or_else(
                        || "Resize terminal pane".to_owned(),
                        |state| self.card_display_title(state).to_owned(),
                    ),
                };
                CardEdgeProps::Splitter {
                    id: chrome.map_or_else(
                        || card_control_id(id, "resize"),
                        |chrome| chrome.resize_id.clone(),
                    ),
                    label,
                    width: FloatBits(width),
                    minimum: FloatBits(limits.minimum),
                    maximum: FloatBits(limits.maximum),
                    default_width: default_splitter_width,
                    disabled: self.modal_is_open() || self.pane_layout_write_held(id),
                }
            } else {
                CardEdgeProps::None
            }
        } else if show_resize_splitter {
            CardEdgeProps::Rule
        } else {
            CardEdgeProps::None
        };
        CardChromeProps {
            edge,
            tiling: self.pane_tiling(),
            at_window_edge: self.workspace.card_at_viewport_edge() == Some(id),
            active: focused && self.settings.pane_highlight_active,
        }
    }

    pub(super) fn terminal_content_props(
        &self,
        id: CardId,
        handle: &TerminalSurface,
        card: Option<&CardState>,
        chrome: Option<&CardChrome>,
        card_focused: bool,
    ) -> TerminalContentProps {
        let find_entry = self.terminal_ui.find.get(&id);
        let ended = self.ended_terminal(id).is_some();
        let takes_input = self.terminal_takes_input(id);
        let close_pending = self.terminal_close_pending(id);
        let focus_id = chrome.map_or_else(
            || workspace_widget::card_focus_id(id),
            |chrome| chrome.focus_id.clone(),
        );
        let working_directory = self
            .terminal_ui
            .working_directories
            .get(&id)
            .cloned()
            .or_else(|| {
                card.and_then(|card| match &card.kind {
                    CardKind::Terminal(session) => Some(session.launch.working_directory.clone()),
                    _ => None,
                })
            })
            .unwrap_or_else(|| STARTING_DIRECTORY.clone());
        let accessible_title = chrome
            .map(|chrome| chrome.title.as_str())
            .filter(|title| !title.is_empty())
            .or_else(|| {
                card.map(|card| self.card_display_title(card))
                    .filter(|title| !title.is_empty())
            })
            .map_or_else(
                || "Terminal".to_owned(),
                |title| title.chars().take(80).collect::<String>(),
            );
        let keyboard_focus_override = {
            let keyboard_focus = self.card_keyboard_focus(id);
            (keyboard_focus != focus_id).then_some(keyboard_focus)
        };
        let find = self.terminal_find_props(id);
        let find_bar_clearance_bits = if find.is_some() {
            self.pane_corner_clearance(id).to_bits()
        } else {
            0.0_f32.to_bits()
        };
        TerminalContentProps {
            id,
            surface: TerminalSurfaceProp(handle.clone()),
            accessible_title,
            focus_id,
            keyboard_focus_override,
            card_focused,
            in_review: self.terminal_ui.review_card == Some(id),
            width_settled: self.workspace.width_is_settled(id),
            working_directory,
            read_only: !takes_input
                || ((card_focused || self.landed_on(id)) && self.automation_pane_needs_open(id)),
            relaunch_on_submit: ended && !close_pending,
            accepts_file_drop: takes_input && !self.pane_content_inputs_blocked(id),
            selection_reset: find_entry.map_or(0, |find| find.selection_reset),
            select_all_request: find_entry.map_or(0, |find| find.select_all_request),
            find,
            find_bar_clearance_bits,
            context_menu: self.terminal_context_menu_props(id),
            save_notice: self.terminal_save_notice_props(id),
            automation_requests: self.automation_request_props(id),
            switch_pending: self.terminal_switch_pending(id),
        }
    }

    pub(super) fn terminal_footer_props(
        &self,
        id: CardId,
        closing_terminal: bool,
        pane_offers_actions: bool,
    ) -> Option<TerminalFooterProps> {
        if let Some(session) = self.ended_terminal(id).filter(|_| !closing_terminal) {
            Some(TerminalFooterProps::Ended(Box::new(
                self.ended_terminal_footer_props(id, session, pane_offers_actions),
            )))
        } else if let Some(session) = self.terminal_left_running(id).filter(|_| !closing_terminal) {
            Some(TerminalFooterProps::LeftRunning {
                headline: terminal_end_ui::left_running_headline(session),
                close_asks: self.asks(terminal_close::QUESTION),
            })
        } else if !closing_terminal
            && let Some(CardRuntime::Terminal(handle)) = self.cards.get(&id)
            && let Some(at) = handle
                .agent_activity()
                .and_then(|activity| activity.last_scheduled_at)
        {
            let when = jiff::Timestamp::from_millisecond(at as i64)
                .map(|when| when.to_zoned(jiff::tz::TimeZone::system()))
                .map(|when| when.strftime("%b %-d, %H:%M").to_string())
                .unwrap_or_else(|_| crate::chat::clock_label(at));
            Some(TerminalFooterProps::LastScheduled(format!(
                "Last scheduled run at {when}"
            )))
        } else {
            None
        }
    }

    fn terminal_pane_props(
        &self,
        id: CardId,
        focused: bool,
        env: &Rc<GlobalPaneEnv>,
        handle: &TerminalSurface,
    ) -> TerminalPaneProps {
        let card = self.card_state(id);
        let chrome = self.card_chrome.get(&id);
        let card_focused = self.pane_takes_keys(id, focused);
        let closing_terminal =
            self.terminal_close_state.closed_cards.contains(&id) || self.terminal_close_pending(id);
        let pane_offers_actions = self.terminal_retry_pending(id);

        let content = self.terminal_content_props(id, handle, card, chrome, card_focused);
        let footer = self.terminal_footer_props(id, closing_terminal, pane_offers_actions);
        let closed_inspector = (card.is_some() && self.pane_has_inspector(id))
            .then(|| self.closed_inspector_props(id));
        let default_splitter_width =
            FloatBits(self.settings.default_column_fraction * self.workspace.viewport_width());
        let chrome_props = self.card_chrome_props(
            id,
            card,
            chrome,
            focused,
            env.has_multiple_panes,
            default_splitter_width,
        );
        let slot_corner = env.slots_shown.then(|| self.slot_corner_props(id));

        TerminalPaneProps {
            env: Rc::clone(env),
            content,
            footer,
            closed_inspector,
            chrome: chrome_props,
            slot_corner,
        }
    }

    pub(super) fn workspace_card_element(
        &self,
        id: CardId,
        focused: bool,
        env: &Rc<GlobalPaneEnv>,
    ) -> CardElement<'_, Message> {
        let tracing = crate::ui_trace::enabled();
        let label = if tracing {
            self.card_trace_label(id)
        } else {
            ""
        };
        let _part = tracing.then(|| crate::ui_trace::part(crate::ui_trace::Phase::View, label));

        let element = if let Some(CardRuntime::Terminal(handle)) = self.cards.get(&id)
            && self.saved_terminal_view(id).is_none()
        {
            // A drag that closed the inspector still holds its handle.
            if self.pane_inspector_layout(id).is_none() && !self.pane_inspectors.is_dragged(id) {
                let props = self.terminal_pane_props(id, focused, env, handle);
                CardElement::retained_pure(props, build_terminal_pane)
            } else {
                // While the inspector is open, its source-control commit editor
                // borrows frame-scoped state, so we run in `RetainedSubtree::live`
                // mode with the exact same `TerminalPaneProps` type parameter to
                // avoid remounting the terminal when toggling the inspector.
                let pane = self.card_view(id, focused, env.has_multiple_panes);
                CardElement::Live(cagents_ui_kit::retained_subtree::live::<
                    TerminalPaneProps,
                    Message,
                >(pane))
            }
        } else {
            CardElement::Live(self.card_view(id, focused, env.has_multiple_panes))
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
        app.refresh_ui.focused = true;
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
            &app.input_focus.input_trace,
            app.workspace.viewport_width(),
            app.workspace_scroll_id.clone(),
            move |context| app.workspace_card_element(context.id, context.focused, &env),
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
                keeps: |id| app.keeps_pane(id),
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
            app.status = Some(TransientNotice::success(
                Raised::Background,
                "unrelated window activity",
            ));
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

        // Plain news on unfocused `first` frames no pane and rebuilds none.
        let before = terminal_pane_builds();
        app.sidebar_state
            .restore_unread_updates(std::collections::BTreeMap::from([(first, None)]));
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 0);

        // Failure marks the sidebar and tab without framing the pane itself,
        // so it rebuilds no retained terminal subtree.
        let before = terminal_pane_builds();
        app.sidebar_state
            .set_failures(std::collections::BTreeMap::from([(
                first,
                crate::agent::standing::Failure::Failed,
            )]));
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 0);

        // Blurring the window invalidates ONLY the focused pane (`second`),
        // not the unfocused pane (`first`).
        let before = terminal_pane_builds();
        app.refresh_ui.focused = false;
        step(&app, &mut tree);
        assert_eq!(terminal_pane_builds() - before, 1);
        app.refresh_ui.focused = true;
        step(&app, &mut tree);

        // Opening and closing the inspector on `second` transitions cleanly
        // through `RetainedPure -> Live -> RetainedPure` WITHOUT remounting the
        // terminal's widget tree (its boxed `Tree::state` allocation and focus
        // state stay identical), and returns to 0 rebuilds once closed and
        // settled.
        let second_focus_id = app.card_chrome.get(&second).unwrap().focus_id.clone();
        let state_addr_of = |tree: &Tree| -> usize {
            match &tree
                .find(&second_focus_id)
                .expect("terminal widget mounted in state tree")
                .state
            {
                cosmic::iced::advanced::widget::tree::State::Some(boxed) => {
                    std::ptr::from_ref(boxed.as_ref()) as *const () as usize
                }
                cosmic::iced::advanced::widget::tree::State::None => {
                    panic!("terminal widget must hold mounted state")
                }
            }
        };
        let state_addr_before_open = state_addr_of(&tree);

        app.open_pane_inspector_now(second);
        step(&app, &mut tree);
        assert_eq!(
            state_addr_of(&tree),
            state_addr_before_open,
            "opening inspector must keep the terminal's mounted state without replacing Holder"
        );

        let _ = app.set_pane_inspector_open(second, false);
        app.settle_pane_inspectors();
        let before = terminal_pane_builds();
        step(&app, &mut tree);
        assert_eq!(
            state_addr_of(&tree),
            state_addr_before_open,
            "closing inspector must keep the terminal's mounted state without replacing Holder"
        );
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

        let mut retained = app.workspace_card_element(first, true, &env).into_element();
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

        // A transcript still being looked for offers nothing to press.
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
        assert_eq!(terminal_pane_builds() - before, 0);
        assert!(
            !labels.iter().any(|label| label.contains("transcript")),
            "{labels:?}"
        );

        // Probe finishes `pending -> available`: props must invalidate
        // and footer must offer "Open transcript folder".
        let before = terminal_pane_builds();
        drop(
            app.update_terminal_failure(super::terminal_failure::Action::Probed {
                card: first,
                operation: op1,
                result: Ok(()),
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
            "probe pending -> available must invalidate ended terminal props"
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
                result: Err(crate::transcript_location::Unavailable::MetadataMissing),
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
        assert_eq!(terminal_pane_builds() - before, 0);
        assert!(
            !labels.iter().any(|label| label.contains("transcript")),
            "{labels:?}"
        );

        // Changing `diagnostic_intent` (launch arguments embedded in
        // `TerminalSource` without altering program, cwd, or exit status) must
        // invalidate the ended terminal props.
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
            "diagnostic_intent / TerminalSource change must invalidate ended terminal props"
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
