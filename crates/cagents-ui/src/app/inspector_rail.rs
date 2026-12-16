//! The rail an open inspector collapses to in a pane too narrow to dock it.
//!
//! It keeps the pane's agent's status and how much work it did in view along
//! the pane's trailing edge, and pressing it expands the whole inspector
//! over the pane's content. Everything it shows is read from state the
//! update already keeps: the pane's activity, and the Work count its
//! conversation's list was counted for when it arrived.

use super::*;

/// How wide the rail's card is: a toolbar control and the card's padding.
pub(super) const RAIL_WIDTH: f32 =
    design::PRIMARY_CONTROL_SIZE + 2.0 * pane_inspector::CARD_PADDING;

/// What the rail says.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Summary {
    /// The activity block's glyph, or the inspector's own icon for a pane
    /// whose activity is not shown.
    pub(super) glyph: Icon,
    /// What the activity block's first row says, if it is shown.
    pub(super) status: Option<String>,
    /// How many rows the Work section lists, once it has listed any.
    pub(super) work: Option<usize>,
}

impl Summary {
    /// What the rail's marks say, such as "Working · 3 in Work", if any.
    fn marks(&self) -> Option<String> {
        let mut parts: Vec<String> = self.status.iter().cloned().collect();
        if let Some(work) = self.work {
            parts.push(format!("{work} in Work"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// The rail's accessible name: what its marks say, then what it does.
    pub(super) fn label(&self) -> String {
        match self.marks() {
            Some(marks) => format!("{marks}. Show inspector"),
            None => "Show inspector".to_owned(),
        }
    }

    /// The rail's tooltip: what it does, with the shortcut that does it,
    /// and what its marks say beneath.
    pub(super) fn tip_with_shortcut(
        &self,
        shortcut: Option<&str>,
    ) -> crate::interaction::RichTip<'static> {
        let tip = crate::interaction::RichTip::new("Show inspector")
            .shortcut_maybe(shortcut.map(str::to_owned));
        match self.marks() {
            Some(marks) => tip.note(marks),
            None => tip,
        }
    }
}

impl Cagents {
    /// What `card`'s rail shows.
    pub(super) fn inspector_rail_summary(&self, card: CardId) -> Summary {
        let status = self
            .card_state(card)
            .and_then(|state| self.activity_status(card, state));
        // As the Work section's header counts it: only once listed, and
        // only when there is something to count.
        let work = (self.tracks_work(card)
            && self.work_phase(card) == pull_request_ui::WorkPhase::Listed)
            .then(|| self.work_count(card))
            .filter(|count| *count > 0);
        Summary {
            glyph: status
                .as_ref()
                .map_or(Icon::SplitPanel, |status| status.glyph),
            status: status.map(|status| status.label),
            work,
        }
    }

    /// `card`'s rail: one control that expands the inspector over the
    /// content, on a narrow card of the inspector's own surface.
    pub(super) fn inspector_rail(&self, card: CardId) -> Element<'static, Message> {
        let summary = self.inspector_rail_summary(card);
        let shortcut = workspace_widget::primary_shortcut(
            workspace_widget::GlobalShortcut::ToggleInspector,
            &self.settings.keyboard_shortcuts,
        );
        inspector_rail_view(
            card,
            self.pane_inspector_rail_id(card),
            &summary,
            self.card_trailing_gap(card),
            shortcut.as_deref(),
            self.modal_is_open(),
        )
    }
}

pub(super) fn inspector_rail_view(
    card: CardId,
    id: widget::Id,
    summary: &Summary,
    trailing_gap: f32,
    toggle_shortcut: Option<&str>,
    modal_open: bool,
) -> Element<'static, Message> {
    let label = summary.label();
    let tip = summary.tip_with_shortcut(toggle_shortcut);
    let mut marks: Vec<Element<'static, Message>> = vec![
        widget::container(inspector_activity::status_mark(summary.glyph))
            .center_x(Length::Fill)
            .center_y(Length::Fixed(design::PRIMARY_CONTROL_SIZE))
            .into(),
    ];
    if let Some(work) = summary.work {
        marks.push(
            widget::column::with_children(vec![
                crate::ui_controls::passive_icon(Icon::PullRequest, design::COMPACT_ICON_SIZE),
                crate::ui_controls::count_badge(
                    work.to_string(),
                    crate::ui_controls::CountTone::Neutral,
                ),
            ])
            .spacing(space::XXS)
            .align_x(Alignment::Center)
            .width(Length::Fill)
            .into(),
        );
    }
    let content = widget::column::with_children(marks)
        .spacing(space::XS)
        .width(Length::Fill);
    let expand = (!modal_open).then_some(Message::ExpandPaneInspector(card));
    let button = widget::button::custom(content)
        .name(label)
        .id(id)
        .class(crate::ui_controls::control_style(false, None))
        .padding([space::XXS, 0.0])
        .width(Length::Fill)
        .on_press_maybe(expand.clone());
    // Space presses it as Enter does.
    let button = crate::interaction::focused_key(button, move |event| {
        expand
            .clone()
            .filter(|_| crate::interaction::is_space_press(event))
    });
    // Beside the pane's edge, it shows its tooltip beside it, level with
    // the pointer, rather than above it over the pane's header.
    let button = crate::interaction::tooltip_beside(button, tip);
    // The inspector's card, narrowed to its marks, where the open card
    // would float.
    widget::container(
        design::floating_primary_layer(button)
            .padding(pane_inspector::CARD_PADDING)
            .width(Length::Fixed(RAIL_WIDTH)),
    )
    .padding(
        Padding::ZERO
            .top(pane_inspector::CARD_GAP)
            .bottom(pane_inspector::CARD_GAP)
            .left(pane_inspector::CARD_GAP)
            .right(trailing_gap),
    )
    .align_y(Alignment::Start)
    .height(Length::Fill)
    .into()
}
