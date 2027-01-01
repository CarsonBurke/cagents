//! Retained subtrees for the workspace title bar: each tab's body, the
//! trailing `+` new-tab control, and the right-hand workflow tools.
//!
//! When no title-bar popup is open (and a tab carries no frame-scoped landing
//! or pull-request key hook), each control builds through a pure function
//! pointer `fn(&Props) -> Element<'static, Message>` inside
//! [`cagents_ui_kit::retained_subtree::RetainedSubtree::pure`]. Unchanged
//! frames skip widget construction, tree diffing, named-state sweeping, and
//! layout/text-shaping (`FadeText`) while keeping `context_menu_lazy` on each
//! tab live and lazy. Opening a popup or landing hook switches to
//! [`cagents_ui_kit::retained_subtree::RetainedSubtree::live`] with the same
//! `Props` type parameter so widget state and focus never reset.

use super::*;

#[cfg(test)]
thread_local! {
    static TAB_BODY_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static NEW_TAB_CONTROL_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static WORKFLOW_HEADER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn tab_body_builds() -> usize {
    TAB_BODY_BUILDS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(super) fn new_tab_control_builds() -> usize {
    NEW_TAB_CONTROL_BUILDS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(super) fn workflow_header_builds() -> usize {
    WORKFLOW_HEADER_BUILDS.with(std::cell::Cell::get)
}

/// Visual environment inputs read implicitly by cosmic/iced during layout and
/// draw so theme, scale, or typography changes invalidate cached title-bar
/// subtrees.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ChromeThemeKey {
    app_theme: settings::AppTheme,
    system_is_dark: bool,
    system_is_high_contrast: bool,
    ui_scale_bits: u32,
    scale_factor_bits: u32,
    typography_epoch: u64,
}

#[derive(Clone, PartialEq, Eq)]
enum TabLeadingMark {
    Spinner,
    Warning,
    Ceditor,
    Download,
    Issue,
    Provider(crate::agent::Provider),
    Generic(Icon),
}

#[derive(Clone, PartialEq, Eq)]
struct TabSwitchProps {
    is_chat: bool,
    label: &'static str,
    blocker: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct TabCloseProps {
    label: String,
    shortcut: Option<String>,
    id: widget::Id,
    enabled: bool,
    is_workspace_slot: bool,
}

#[derive(Clone, PartialEq)]
pub(super) struct TabBodyProps {
    theme: ChromeThemeKey,
    id: CardId,
    width_bits: u32,
    focused: bool,
    hovered: bool,
    compact: bool,
    mark: TabLeadingMark,
    visible_title: String,
    suffix: Option<String>,
    focus_id: widget::Id,
    tab_id: widget::Id,
    accessible_name: String,
    tip: String,
    unsaid: String,
    slot_mark: Option<(usize, bool)>,
    has_works_in: bool,
    marked_attention: sidebar::AttentionSummary,
    stop_dictating: Option<chat_ui::Target>,
    switch: Option<TabSwitchProps>,
    close: Option<TabCloseProps>,
    is_workspace_slot: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct NewTabControlProps {
    theme: ChromeThemeKey,
    enabled: bool,
    slots_shown: bool,
    shortcuts: [Option<String>; 3],
    use_surface_popover: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct WorkflowSlotsProps {
    installed: bool,
    full: bool,
    compact_add: bool,
    used: usize,
    most: usize,
    toggle_shortcut: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
struct WorkflowNoticeProps {
    severity: NoticeSeverity,
    retiring_marker: bool,
    use_surface_popover: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct WorkflowHeaderProps {
    theme: ChromeThemeKey,
    modal_open: bool,
    slots: Option<WorkflowSlotsProps>,
    all_inspectors: Option<(bool, Option<String>)>,
    commands: (bool, Option<String>),
    candidates: (bool, usize, Option<String>),
    notice: Option<WorkflowNoticeProps>,
}

fn close_tab_message(id: CardId, is_workspace_slot: bool) -> Message {
    if is_workspace_slot {
        Message::Slots(slots::Action::Remove(id))
    } else {
        Message::CloseCard(id)
    }
}

fn closed_chrome_popover(
    popup: Popup,
    anchor: impl Into<Element<'static, Message>>,
    use_surface_popover: bool,
) -> Element<'static, Message> {
    #[cfg(target_os = "linux")]
    if use_surface_popover {
        return crate::ui_controls::surface_popover(anchor, None, popup.close());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = use_surface_popover;
    let position = if popup.opens_above() {
        widget::popover::Position::Top
    } else {
        widget::popover::Position::Bottom
    };
    if popup.scrolls() {
        crate::ui_controls::scrolling_popover(anchor, None, position, popup.close())
    } else {
        crate::ui_controls::popover(anchor, None, position, popup.close())
    }
}

fn build_tab_body(props: &TabBodyProps) -> Element<'static, Message> {
    #[cfg(test)]
    TAB_BODY_BUILDS.with(|builds| builds.set(builds.get() + 1));

    let id = props.id;
    let width = f32::from_bits(props.width_bits);
    let focused = props.focused;
    let hovered = props.hovered;
    let compact = props.compact;

    let mark: Element<'static, Message> = match props.mark {
        TabLeadingMark::Spinner => crate::ui_controls::activity_spinner(
            design::TAB_STATUS_ICON_SIZE as f32,
            design::accent_color,
        ),
        TabLeadingMark::Warning => Icon::Warning
            .handle()
            .icon()
            .size(design::TAB_STATUS_ICON_SIZE)
            .into(),
        TabLeadingMark::Ceditor => crate::ui_controls::ceditor_icon()
            .icon()
            .size(design::ROW_ICON_SIZE)
            .into(),
        TabLeadingMark::Download => Icon::Download
            .handle()
            .icon()
            .size(design::ROW_ICON_SIZE)
            .into(),
        TabLeadingMark::Issue => Icon::Issue
            .handle()
            .icon()
            .size(design::ROW_ICON_SIZE)
            .into(),
        TabLeadingMark::Provider(provider) => crate::ui_controls::provider_icon(provider)
            .icon()
            .size(design::ROW_ICON_SIZE)
            .into(),
        TabLeadingMark::Generic(icon) => icon.handle().icon().size(design::ROW_ICON_SIZE).into(),
    };

    let mut title_children = vec![
        widget::container(mark)
            .center_x(f32::from(design::ROW_ICON_SIZE))
            .into(),
        crate::ui_controls::fade_text(props.visible_title.clone())
            .width(Length::Fill)
            .into(),
    ];
    if let Some(suffix) = &props.suffix {
        title_children.push(
            design::caption(suffix.clone())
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
    .id(props.focus_id.clone())
    .name(props.accessible_name.clone())
    .class(crate::tab_strip::title_style())
    .padding(if compact {
        [0.0, 0.0]
    } else {
        [0.0, space::XS]
    })
    .width(Length::Fill)
    .height(Length::Fill)
    .on_press(Message::FocusCard(id));

    let title_control = crate::interaction::focused_key(title_control, move |event| {
        crate::interaction::is_plain_down(event).then_some(Message::FocusCard(id))
    });
    let title_entry: Element<'static, Message> = crate::interaction::tooltip_described(
        crate::reorder::handle(title_control, id),
        props.tip.clone(),
        props.unsaid.clone(),
    );
    let leading: Element<'static, Message> = match props.slot_mark {
        Some((slot, target)) => {
            widget::row::with_children(vec![slots::slot_number(slot, target), title_entry])
                .align_y(Alignment::Center)
                .height(Length::Fill)
                .spacing(space::XXS)
                .width(Length::Fill)
                .into()
        }
        None => title_entry,
    };

    let mut mark_items: Vec<Element<'static, Message>> = Vec::new();
    if props.has_works_in {
        mark_items.push(crate::ui_controls::passive_icon(
            Icon::Folder.handle(),
            design::TAB_STATUS_ICON_SIZE,
        ));
    }
    mark_items.extend(sidebar::pane_attention_indicator(props.marked_attention));
    let marks = (!mark_items.is_empty()).then(|| {
        widget::row::with_children(mark_items)
            .align_y(Alignment::Center)
            .spacing(space::XXS)
            .into()
    });

    let stop_dictating: Option<Element<'static, Message>> = props.stop_dictating.map(|target| {
        crate::ui_controls::icon_button(Icon::Microphone, "Microphone on: stop dictating")
            .selected(true)
            .tone(crate::design::Tone::Themed(design::accent_color))
            .id(card_control_id(id, "stop-dictating"))
            .on_press(Message::ChatUi(chat_ui::Action::DictationStop(target)))
            .into()
    });

    let mut action_items: Vec<Element<'static, Message>> = Vec::with_capacity(2);
    if let Some(switch) = &props.switch {
        let ready = switch.blocker.is_none();
        let control = crate::ui_controls::icon_button(
            if switch.is_chat {
                Icon::Terminal
            } else {
                Icon::Chat
            },
            switch.label,
        )
        .id(card_control_id(id, "switch"))
        .on_press_maybe(ready.then_some(Message::ChatUi(chat_ui::Action::Switch(id))));
        let control = if compact {
            control.compact()
        } else {
            control.dense()
        };
        action_items.push(match &switch.blocker {
            Some(reason) => control.disabled_reason(reason.clone()).into(),
            None => control.into(),
        });
    }
    if let Some(close) = &props.close {
        let close_label: crate::interaction::TipBody<'static> = if focused {
            crate::interaction::RichTip::new(close.label.clone())
                .shortcut_maybe(close.shortcut.clone())
                .into()
        } else {
            crate::interaction::TipBody::from(close.label.clone())
        };
        let control = crate::ui_controls::icon_button(Icon::Close, close_label)
            .on_press_maybe(
                close
                    .enabled
                    .then(|| close_tab_message(id, close.is_workspace_slot)),
            )
            .id(close.id.clone());
        action_items.push(if compact {
            control.compact().into()
        } else {
            control.dense().into()
        });
    }

    let region = crate::ui_controls::hover_reveal::Region::new();
    let mut body = crate::ui_controls::row_end(leading, marks)
        .gap(space::XXS)
        .end_inset(space::XS)
        .height(Length::Fill);
    if !action_items.is_empty() {
        let actions = widget::container(
            widget::row::with_children(action_items)
                .align_y(Alignment::Center)
                .spacing(0.0),
        )
        .padding(Padding::ZERO.right(space::XXS));
        body = body.tab_actions(actions, &region, id, focused, hovered);
    }
    let tab_content: Element<'static, Message> = match stop_dictating {
        Some(mic) => widget::row::with_children(vec![body.into(), mic])
            .align_y(Alignment::Center)
            .height(Length::Fill)
            .spacing(space::XXS)
            .into(),
        None => body.into(),
    };
    let tab_box = widget::container(tab_content)
        .padding(Padding::ZERO.left(space::XS))
        .height(design::PRIMARY_CONTROL_SIZE)
        .id(props.tab_id.clone())
        .width(width)
        .class(cosmic::theme::Container::custom(move |theme| {
            crate::tab_strip::tab_style(theme, focused, hovered)
        }));
    let tab = crate::tab_strip::middle_click_close(
        crate::ui_controls::hover_reveal::region(tab_box, &region),
        close_tab_message(id, props.is_workspace_slot),
    );
    let tab = crate::tab_strip::focus_outline(tab, props.focus_id.clone());
    iced::widget::mouse_area(tab)
        .on_enter(Message::ChromeUi(Action::HoverTab(Some(id))))
        .on_exit(Message::ChromeUi(Action::UnhoverTab(id)))
        .into()
}

fn build_new_tab_control(props: &NewTabControlProps) -> Element<'static, Message> {
    #[cfg(test)]
    NEW_TAB_CONTROL_BUILDS.with(|builds| builds.set(builds.get() + 1));

    const LABELS: [&str; 3] = ["Chat", "Terminal", "Editor"];
    let control = command(
        Icon::Plus,
        crate::interaction::RichTip::new(if props.slots_shown {
            "New pane in slot"
        } else {
            "New tab"
        })
        .rows(LABELS.into_iter().zip(props.shortcuts.iter()).filter_map(
            |(label, chord)| {
                chord
                    .as_ref()
                    .map(|chord| crate::interaction::TipRow::shortcut(label, chord.clone()))
            },
        )),
        widget::Id::new(TOOLBAR_FOCUS_ID),
        props
            .enabled
            .then_some(Message::ChromeUi(Action::ToggleNewTab)),
    );
    closed_chrome_popover(Popup::NewTab, control, props.use_surface_popover)
}

fn build_workflow_header(props: &WorkflowHeaderProps) -> Element<'static, Message> {
    #[cfg(test)]
    WORKFLOW_HEADER_BUILDS.with(|builds| builds.set(builds.get() + 1));

    let enabled = !props.modal_open;
    let mut items: Vec<Element<'static, Message>> = Vec::with_capacity(4);
    if let Some(slots) = &props.slots {
        if slots.installed {
            let pressable = !slots.full && enabled;
            let full_reason = format!(
                "Slots full ({} of {}): raise Most panes side by side in Settings > Appearance",
                slots.used, slots.most
            );
            let open_tip = format!("Add slot ({} of {})", slots.used, slots.most);
            let add: Element<'static, Message> = if slots.compact_add {
                let mut control = crate::ui_controls::icon_button(Icon::Plus, open_tip)
                    .name("Add slot")
                    .id(widget::Id::new(slots::ADD_CONTROL_ID))
                    .on_press_maybe(
                        pressable.then_some(Message::Slots(slots::Action::Pick(slots::Pick::Add))),
                    );
                if slots.full {
                    control = control.disabled_reason(full_reason);
                }
                control.into()
            } else {
                let mut control = crate::ui_controls::button::quiet("Add slot")
                    .icon(Icon::Plus)
                    .compact()
                    .id(widget::Id::new(slots::ADD_CONTROL_ID))
                    .on_press_maybe(
                        pressable.then_some(Message::Slots(slots::Action::Pick(slots::Pick::Add))),
                    );
                if slots.full {
                    control = control.disabled_reason(full_reason);
                    control.into()
                } else {
                    crate::interaction::tooltip(control, open_tip)
                }
            };
            items.push(add);
        }
        let toggle_tip = crate::interaction::RichTip::new(if slots.installed {
            "Leave workspace"
        } else {
            "Enter workspace"
        })
        .shortcut_maybe(slots.toggle_shortcut.clone());
        items.push(
            crate::ui_controls::icon_button(Icon::Grid, toggle_tip)
                .id(widget::Id::new(slots::CONTROL_ID))
                .selected(slots.installed)
                .on_press_maybe(enabled.then_some(Message::Slots(slots::Action::Toggle)))
                .into(),
        );
        items.push(Cagents::workflow_header_divider().into());
    }

    let mut controls: Vec<Element<'static, Message>> = Vec::with_capacity(4);
    if let Some((open, shortcut)) = &props.all_inspectors {
        let tip = crate::interaction::RichTip::new(pane_inspector::all_inspectors_label(*open))
            .shortcut_maybe(shortcut.clone());
        controls.push(
            crate::ui_controls::icon_button(Icon::SplitPanel, tip)
                .id(widget::Id::new(pane_inspector::ALL_INSPECTORS_CONTROL_ID))
                .name("Inspectors")
                .pressed(*open)
                .on_press_maybe(enabled.then_some(Message::RunCommand(
                    workspace_widget::GlobalShortcut::ToggleAllInspectors,
                )))
                .into(),
        );
    }
    let (commands_selected, commands_shortcut) = &props.commands;
    controls.push(
        crate::ui_controls::icon_button(
            Icon::Command,
            crate::interaction::RichTip::new("Saved commands")
                .shortcut_maybe(commands_shortcut.clone()),
        )
        .id(widget::Id::new("commands.control"))
        .selected(*commands_selected)
        .on_press_maybe(enabled.then_some(Message::RunCommand(
            workspace_widget::GlobalShortcut::RunSavedCommand,
        )))
        .into(),
    );
    let (candidates_selected, reviews, candidates_shortcut) = &props.candidates;
    let candidates_name: Cow<'static, str> = match *reviews {
        0 => Cow::Borrowed("Candidates"),
        1 => Cow::Borrowed("Candidates, 1 pull request needs your review"),
        count => Cow::Owned(format!(
            "Candidates, {count} pull requests need your review"
        )),
    };
    let candidates_tip = crate::interaction::RichTip::new(candidates_name)
        .shortcut_maybe(candidates_shortcut.clone())
        .note("Your pull requests and branches in progress");
    controls.push(crate::ui_controls::counted(
        crate::ui_controls::icon_button(Icon::DraftPullRequest, candidates_tip)
            .id(widget::Id::new("candidates.control"))
            .selected(*candidates_selected)
            .on_press_maybe(enabled.then_some(Message::RunCommand(
                workspace_widget::GlobalShortcut::OpenCandidates,
            ))),
        *reviews,
    ));

    if let Some(notice) = &props.notice {
        let severity = notice.severity;
        let label = match severity {
            NoticeSeverity::Success => "Notices: done",
            NoticeSeverity::News => "Notices: something new",
            NoticeSeverity::Progress => "Notices: in progress",
            NoticeSeverity::Warning => "Notices: needs attention",
            NoticeSeverity::Error => "Notices: something failed",
        };
        let tone = match severity {
            NoticeSeverity::Success => design::success_color,
            NoticeSeverity::News => design::muted_color,
            NoticeSeverity::Progress => design::activity_color,
            NoticeSeverity::Warning => design::warning_color,
            NoticeSeverity::Error => design::destructive_color,
        };
        let control = match severity.icon() {
            Some(icon) => crate::ui_controls::icon_button(icon, label),
            None => crate::ui_controls::activity_button(tone, label),
        }
        .selected(false)
        .on_press_maybe(enabled.then_some(Message::ChromeUi(Action::ToggleNotices)))
        .id(widget::Id::new(NOTICES_CONTROL_ID))
        .tone(design::Tone::Themed(tone));
        let anchor = widget::container(control).id(widget::Id::new(if notice.retiring_marker {
            RETIRING_NOTICES_ID
        } else {
            "chrome.notices.anchor"
        }));
        controls.push(closed_chrome_popover(
            Popup::Notices,
            anchor,
            notice.use_surface_popover,
        ));
    }

    items.push(
        widget::row::with_children(controls)
            .spacing(space::XXS)
            .into(),
    );
    widget::row::with_children(items)
        .spacing(space::XXS)
        .align_y(Alignment::Center)
        .into()
}

impl Cagents {
    pub(super) fn chrome_theme_key(&self) -> ChromeThemeKey {
        let system = self.core.system_theme().cosmic();
        ChromeThemeKey {
            app_theme: self.settings.app_theme,
            system_is_dark: system.is_dark,
            system_is_high_contrast: system.is_high_contrast,
            ui_scale_bits: self.settings.ui_scale.to_bits(),
            scale_factor_bits: self.window_geometry.scale_factor.to_bits(),
            typography_epoch: design::typography_epoch(),
        }
    }

    fn use_surface_popover(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            super::chrome_popup::surfaces()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    fn tab_has_bot_chip(&self, id: CardId) -> bool {
        self.card_state(id)
            .is_some_and(|card| card.kind == CardKind::Automations)
            && self.automation_ui.shown_bot().is_some()
    }

    fn tab_card_icon_key(&self, id: CardId) -> TabLeadingMark {
        let kind = self.card_state(id).map(|card| &card.kind);
        if matches!(kind, Some(CardKind::Repository(_))) {
            return TabLeadingMark::Ceditor;
        }
        if matches!(kind, Some(CardKind::Automations)) && self.automation_ui.shows_import() {
            return TabLeadingMark::Download;
        }
        if let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&id)
            && pane.branch.is_none()
            && pane.review.shows_issues()
        {
            return TabLeadingMark::Issue;
        }
        match self.card_provider(id) {
            Some(provider) => TabLeadingMark::Provider(provider),
            None => TabLeadingMark::Generic(self.card_labels(kind).icon),
        }
    }

    pub(super) fn retained_new_tab_control(&self) -> Element<'_, Message> {
        let enabled = !self.modal_is_open();
        let open = self.chrome_ui.popup == Some(Popup::NewTab) && enabled;
        if open {
            return cagents_ui_kit::retained_subtree::RetainedSubtree::<
                NewTabControlProps,
                Message,
            >::live(self.new_tab_control())
            .with_size(iced::Size::new(Length::Shrink, Length::Shrink))
            .into();
        }
        let props = NewTabControlProps {
            theme: self.chrome_theme_key(),
            enabled,
            slots_shown: self.slots_shown(),
            shortcuts: [
                self.shortcut_here(workspace_widget::GlobalShortcut::NewThread),
                self.shortcut_here(workspace_widget::GlobalShortcut::NewTerminal),
                self.shortcut_here(workspace_widget::GlobalShortcut::NewEditor),
            ],
            use_surface_popover: self.use_surface_popover(),
        };
        cagents_ui_kit::retained_subtree::RetainedSubtree::pure(props, build_new_tab_control)
            .with_size(iced::Size::new(Length::Shrink, Length::Shrink))
            .into()
    }

    pub(super) fn retained_workflow_header(&self) -> Option<Element<'_, Message>> {
        let can_retain = !self.titlebar_overflow_folded()
            && !matches!(
                self.chrome_ui.popup,
                Some(Popup::Notices | Popup::Update | Popup::TitleBarOverflow)
            )
            && self.update_control_width() == 0.0;
        if !can_retain {
            let workflow = self.workflow_header();
            return (!workflow.is_empty()).then(|| {
                let row: Element<'_, Message> = widget::row::with_children(workflow)
                    .spacing(space::XXS)
                    .align_y(Alignment::Center)
                    .into();
                cagents_ui_kit::retained_subtree::RetainedSubtree::<WorkflowHeaderProps, Message>::live(row)
                    .with_size(iced::Size::new(Length::Shrink, Length::Shrink))
                    .into()
            });
        }
        let slots = self.slots_enabled().then(|| WorkflowSlotsProps {
            installed: self.slots_ui.installed,
            full: self.slots_full(),
            compact_add: self.slots_add_compact(),
            used: self.slots_ui.slots.cards().len(),
            most: self.panes_side_by_side(),
            toggle_shortcut: workspace_widget::primary_shortcut(
                workspace_widget::GlobalShortcut::ToggleWorkspace,
                &self.settings.keyboard_shortcuts,
            ),
        });
        let all_inspectors = self.header_inspectors_state().map(|open| {
            (
                open,
                workspace_widget::primary_shortcut(
                    workspace_widget::GlobalShortcut::ToggleAllInspectors,
                    &self.settings.keyboard_shortcuts,
                ),
            )
        });
        let commands = (
            self.palette_shows_commands(),
            workspace_widget::primary_shortcut(
                workspace_widget::GlobalShortcut::RunSavedCommand,
                &self.settings.keyboard_shortcuts,
            ),
        );
        let candidates = (
            self.work_card_focused(),
            self.review_requests_waiting(),
            workspace_widget::primary_shortcut(
                workspace_widget::GlobalShortcut::OpenCandidates,
                &self.settings.keyboard_shortcuts,
            ),
        );
        let notice = self
            .notice_control_severity()
            .or(self.chrome_ui.retiring_notice_control)
            .map(|severity| WorkflowNoticeProps {
                severity,
                retiring_marker: self.chrome_ui.retiring_notice_control.is_some()
                    && !self.has_chrome_notices()
                    && !self.modal_is_open()
                    && !self.palette.is_open()
                    && self.chrome_ui.popup.is_none()
                    && self.chrome_ui.rename.is_none(),
                use_surface_popover: self.use_surface_popover(),
            });
        let props = WorkflowHeaderProps {
            theme: self.chrome_theme_key(),
            modal_open: self.modal_is_open(),
            slots,
            all_inspectors,
            commands,
            candidates,
            notice,
        };
        Some(
            cagents_ui_kit::retained_subtree::RetainedSubtree::pure(props, build_workflow_header)
                .with_size(iced::Size::new(Length::Shrink, Length::Shrink))
                .into(),
        )
    }

    pub(super) fn retained_column_header_body(
        &self,
        id: CardId,
        focused: bool,
        width: f32,
    ) -> Option<Element<'_, Message>> {
        if self.landed_on(id)
            || matches!(self.cards.get(&id), Some(CardRuntime::PullRequests(_)))
            || self.tab_has_bot_chip(id)
        {
            return None;
        }
        let card = self.card_state(id);
        let labels = self.card_labels(card.map(|card| &card.kind));
        let chrome = self.card_chrome.get(&id);
        let title = chrome.map_or_else(
            || card.map_or("Column", |card| self.card_display_title(card)),
            CardChrome::tab_title,
        );
        let focus_id = self.card_header_widget_id(id);
        let caption = chrome
            .map(|chrome| Cow::Borrowed(chrome.caption.as_str()))
            .or_else(|| card.map(|card| card_kind_caption(&card.kind)));
        let compact = width < design::TAB_MIN_WIDTH;
        let suffix = chrome.and_then(|chrome| chrome.number_suffix.as_deref());
        let visible_title = suffix
            .and_then(|suffix| title.strip_suffix(suffix))
            .unwrap_or(title);
        let status = self.tab_status(id, labels.starting);
        let attention = self.sidebar_state.card_attention(id);
        let marked = self.tab_attention(id);
        let mark = match status_mark(status.as_ref(), marked, compact) {
            Some(TabMark::Spinner) => TabLeadingMark::Spinner,
            Some(TabMark::Warning) => TabLeadingMark::Warning,
            Some(TabMark::Own) | None => self.tab_card_icon_key(id),
        };
        let provider_label = self
            .card_provider(id)
            .map(crate::agent::Provider::label)
            .filter(|provider| !visible_title.eq_ignore_ascii_case(provider));
        let mut name = chrome.map_or_else(
            || {
                Cow::Owned(card_accessible_name(
                    labels.type_label,
                    title,
                    caption.as_deref().unwrap_or(""),
                    focused,
                ))
            },
            |chrome| Cow::Borrowed(chrome.accessible_name(focused)),
        );
        if let Some(provider) = provider_label
            && !name.contains(provider)
        {
            name = Cow::Owned(format!("{name}, {provider}"));
        }
        if marked.state().is_some() {
            name = Cow::Owned(format!("{name}, {}", marked.pane_description()));
        }
        let mut tip = chrome.map_or_else(
            || {
                Cow::Owned(match caption {
                    Some(caption) => format!("{title}\n{caption}"),
                    None => title.to_owned(),
                })
            },
            |chrome| Cow::Borrowed(chrome.tooltip.as_str()),
        );
        let mut unsaid: Vec<Cow<'_, str>> = Vec::new();
        let mut add = |line: &str| {
            let tip = tip.to_mut();
            tip.push('\n');
            tip.push_str(line);
        };
        if let Some(provider) = provider_label {
            add(provider);
        }
        if attention != sidebar::AttentionSummary::default() {
            add(&attention.pane_description());
            if attention.limited != marked.limited {
                let limited = sidebar::AttentionSummary {
                    limited: attention.limited,
                    usage_wait: attention.usage_wait,
                    ..Default::default()
                };
                unsaid.push(Cow::Owned(limited.pane_description()));
            }
            if attention.unread != 0
                && self.settings.notifications.message_previews
                && let Some(preview) = card
                    .and_then(super::notification_ui::card_session)
                    .and_then(|session| self.notification_ui.previews.get(&session))
            {
                add(&preview.text);
                unsaid.push(Cow::Borrowed(preview.beyond(visible_title)));
            }
        }
        let status_label = status.map(|status| status.label);
        let slot = self.slots_tab_note(id).map(Cow::Owned);
        for line in status_label.into_iter().chain(slot) {
            add(&line);
            unsaid.push(line);
        }

        let is_workspace_slot = self.is_workspace_slot(id);
        let show_actions = focused || width >= COMPACT_HOVER_CLOSE_MIN_WIDTH;
        let switch = (show_actions && self.chat_switch_available(id)).then(|| TabSwitchProps {
            is_chat: matches!(card.map(|state| &state.kind), Some(CardKind::Chat(_))),
            label: self.chat_switch_label(id),
            blocker: self.chat_switch_blocker(id).map(Cow::into_owned),
        });
        let close = show_actions.then(|| {
            let label = if is_workspace_slot {
                format!("Remove {title} from workspace")
            } else {
                chrome.map_or_else(
                    || card_close_name(labels.type_label, title),
                    |chrome| chrome.close_name.clone(),
                )
            };
            TabCloseProps {
                label,
                shortcut: focused
                    .then(|| self.shortcut_here(workspace_widget::GlobalShortcut::CloseFocusedCard))
                    .flatten(),
                id: chrome.map_or_else(
                    || card_control_id(id, "close"),
                    |chrome| chrome.close_id.clone(),
                ),
                enabled: self.close_control_enabled(id),
                is_workspace_slot,
            }
        });
        let props = TabBodyProps {
            theme: self.chrome_theme_key(),
            id,
            width_bits: width.to_bits(),
            focused,
            hovered: self.chrome_ui.hovered_tab == Some(id),
            compact,
            mark,
            visible_title: visible_title.to_owned(),
            suffix: suffix.map(|suffix| suffix.trim().to_owned()),
            focus_id,
            tab_id: chrome.map_or_else(
                || card_control_id(id, "tab"),
                |chrome| chrome.tab_id.clone(),
            ),
            accessible_name: name.into_owned(),
            tip: tip.into_owned(),
            unsaid: unsaid.join("\n"),
            slot_mark: self.slots_tab_slot(id),
            has_works_in: chrome
                .and_then(|chrome| chrome.works_in.as_deref())
                .is_some(),
            marked_attention: marked,
            stop_dictating: self.dictation_microphone_in(id),
            switch,
            close,
            is_workspace_slot,
        };
        Some(
            cagents_ui_kit::retained_subtree::RetainedSubtree::pure(props, build_tab_body)
                .with_size(iced::Size::new(
                    Length::Fixed(width),
                    Length::Fixed(design::PRIMARY_CONTROL_SIZE),
                ))
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::advanced::{layout, widget::Tree};

    #[test]
    fn titlebar_controls_and_tabs_retain_across_unchanged_frames_and_invalidate_on_change() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.workspace.resize_viewport(1280.0);
        let card = app.workspace.focused().expect("focused card");
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(1280.0, 48.0));

        let mut tree = Tree::empty();
        let mut render = |app: &Cagents| {
            let mut element = app.workspace_chrome(
                iced::widget::Space::new()
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into(),
            );
            tree.diff(element.as_widget_mut());
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        };

        let tabs0 = tab_body_builds();
        let plus0 = new_tab_control_builds();
        let workflow0 = workflow_header_builds();
        render(&app);
        let tabs1 = tab_body_builds();
        let plus1 = new_tab_control_builds();
        let workflow1 = workflow_header_builds();
        assert!(tabs1 > tabs0, "first frame builds retained tab body");
        assert!(plus1 > plus0, "first frame builds retained new-tab control");
        assert!(
            workflow1 > workflow0,
            "first frame builds retained workflow header"
        );

        // Unchanged frames must not rebuild any retained titlebar subtree.
        render(&app);
        render(&app);
        assert_eq!(tab_body_builds(), tabs1);
        assert_eq!(new_tab_control_builds(), plus1);
        assert_eq!(workflow_header_builds(), workflow1);

        // Hovering a tab invalidates only that tab's retained body.
        app.chrome_ui.hovered_tab = Some(card);
        render(&app);
        assert_eq!(tab_body_builds(), tabs1 + 1);
        assert_eq!(new_tab_control_builds(), plus1);
        assert_eq!(workflow_header_builds(), workflow1);

        // Opening the NewTab popup transitions to live mode without panicking,
        // and closing it rebuilds the retained control cleanly.
        app.chrome_ui.popup = Some(Popup::NewTab);
        render(&app);
        assert_eq!(new_tab_control_builds(), plus1);
        app.chrome_ui.popup = None;
        render(&app);
        assert_eq!(new_tab_control_builds(), plus1 + 1);

        // Toggling modal state invalidates both new-tab and workflow header.
        let workflow_before = workflow_header_builds();
        app.settings.app_theme = settings::AppTheme::Light;
        render(&app);
        assert!(
            workflow_header_builds() > workflow_before,
            "theme change invalidates retained workflow header"
        );
    }
}
