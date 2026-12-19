//! Native Component Gallery for visual inspection and regression checks of
//! shared shell primitives across dark and light themes.
//!
//! Launches directly through `cagents-ui --component-gallery` (with optional
//! `--theme <catppuccin_mocha|catppuccin_latte|dark|light>`).

use cosmic::{
    Element,
    iced::{self, Alignment, Length},
    widget,
};

use crate::{
    design::{self, Tone, space},
    settings::AppTheme,
};

use super::{
    CountTone, Icon, Segment, ViewTab, badge, button, count_badge, field, option_row,
    segmented_compact, segmented_full_width, segmented_tabs, view_tabs,
};

const SORT_OPTIONS: [&str; 3] = ["Most usage left first", "Soonest reset first", "By name"];
const EFFORT_OPTIONS: [&str; 6] = ["Default", "Low", "Med", "High", "XHigh", "Max"];
const PERMISSION_MODES: [(&str, &str); 6] = [
    (
        "Ask before edits",
        "Review tool requests before allowing them",
    ),
    (
        "Auto-accept edits",
        "Allow file edits; review other tool requests",
    ),
    (
        "Auto",
        "Claude reviews actions; explicit intent can clear soft blocks",
    ),
    ("Plan", "Explore and plan before making changes"),
    ("Don't ask", "Block actions that are not already allowed"),
    ("YOLO", "Skip approval checks"),
];
const MODEL_OPTIONS: [(&str, Option<&str>, Option<&str>); 6] = [
    ("Opus 5.5", Some("Default"), None),
    ("Fable 5.2", None, None),
    ("Sonnet 5.5", None, None),
    ("Haiku 5.5", None, None),
    ("Fable 5.1", None, None),
    ("Haiku 4.5", None, Some("claude-haiku-4-5-20251001")),
];

/// Interactive state for the native component gallery.
#[derive(Debug, Clone)]
pub struct GalleryState {
    pub theme: AppTheme,
    pub model_query: String,
    pub selected_model: usize,
    pub selected_effort: usize,
    pub fast_mode: bool,
    pub permissions_tab: usize,
    pub selected_permission_mode: usize,
    pub sort_order: usize,
    pub provider_filter: usize,
    pub chart_range: usize,
    pub view_tab: usize,
    pub checkbox_on: bool,
    pub toggle_on: bool,
}

impl Default for GalleryState {
    fn default() -> Self {
        Self::with_theme(AppTheme::CatppuccinMocha)
    }
}

impl GalleryState {
    pub fn with_theme(theme: AppTheme) -> Self {
        Self {
            theme,
            model_query: String::new(),
            selected_model: 0,
            selected_effort: 0,
            fast_mode: false,
            permissions_tab: 0,
            selected_permission_mode: 5,
            sort_order: 0,
            provider_filter: 0,
            chart_range: 1,
            view_tab: 0,
            checkbox_on: true,
            toggle_on: true,
        }
    }

    pub fn update(&mut self, message: GalleryMessage) {
        match message {
            GalleryMessage::Theme(theme) => self.theme = theme,
            GalleryMessage::ModelQuery(query) => self.model_query = query,
            GalleryMessage::SelectModel(index) => self.selected_model = index,
            GalleryMessage::SelectEffort(index) => self.selected_effort = index,
            GalleryMessage::FastMode(on) => self.fast_mode = on,
            GalleryMessage::PermissionsTab(index) => self.permissions_tab = index,
            GalleryMessage::SelectPermissionMode(index) => self.selected_permission_mode = index,
            GalleryMessage::SelectSort(index) => self.sort_order = index,
            GalleryMessage::ProviderFilter(index) => self.provider_filter = index,
            GalleryMessage::ChartRange(index) => self.chart_range = index,
            GalleryMessage::ViewTab(index) => self.view_tab = index,
            GalleryMessage::Checkbox(on) => self.checkbox_on = on,
            GalleryMessage::Toggle(on) => self.toggle_on = on,
            GalleryMessage::Noop => {}
        }
    }

    pub fn view(&self) -> Element<'_, GalleryMessage> {
        let themes = [
            (AppTheme::CatppuccinMocha, "Catppuccin Mocha"),
            (AppTheme::CatppuccinLatte, "Catppuccin Latte"),
            (AppTheme::Dark, "COSMIC Dark"),
            (AppTheme::Light, "COSMIC Light"),
        ];
        let header = widget::row::with_children(vec![
            widget::column::with_children(vec![
                design::display("Component Gallery").into(),
                design::description(
                    "Shared shell primitives calibrated for spacing, elevation, nested radii, typography, and state contrast.",
                )
                .into(),
            ])
            .spacing(space::XXS)
            .width(Length::Fill)
            .into(),
            segmented_compact(
                themes
                    .into_iter()
                    .map(|(theme, label)| {
                        Segment::new(label, self.theme == theme)
                            .on_press(GalleryMessage::Theme(theme))
                    })
                    .collect::<Vec<_>>(),
            ),
        ])
        .spacing(space::L)
        .align_y(Alignment::Center);

        let top_row = widget::row::with_children(vec![
            self.model_picker_specimen(),
            self.permissions_popover_specimen(),
            widget::column::with_children(vec![
                self.sort_dropdown_specimen(),
                self.provider_tabs_specimen(),
                self.controls_matrix_specimen(),
            ])
            .spacing(space::XL)
            .width(Length::Fill)
            .into(),
        ])
        .spacing(space::XL)
        .align_y(Alignment::Start);

        widget::scrollable(
            widget::container(
                widget::column::with_children(vec![header.into(), top_row.into()])
                    .spacing(space::XL)
                    .max_width(1360.0),
            )
            .padding(space::XL)
            .width(Length::Fill),
        )
        .direction(iced::widget::scrollable::Direction::Vertical(
            design::scrollbar(),
        ))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn model_picker_specimen(&self) -> Element<'_, GalleryMessage> {
        let rows: Vec<Element<'_, GalleryMessage>> = MODEL_OPTIONS
            .iter()
            .enumerate()
            .map(|(index, (title, tag, desc))| {
                option_row(*title)
                    .tag_maybe(tag.map(Into::into))
                    .description_maybe(desc.map(Into::into))
                    .selected(self.selected_model == index)
                    .on_press(GalleryMessage::SelectModel(index))
                    .into()
            })
            .collect();

        let effort = segmented_full_width(
            EFFORT_OPTIONS
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    Segment::new(*label, self.selected_effort == index)
                        .on_press(GalleryMessage::SelectEffort(index))
                })
                .collect(),
            true,
        );

        let card = widget::container(
            widget::column::with_children(vec![
                field::search("Search models", &self.model_query)
                    .width(Length::Fill)
                    .on_input(GalleryMessage::ModelQuery)
                    .into(),
                widget::column::with_children(rows)
                    .spacing(design::POPOVER_ROW_GAP)
                    .into(),
                design::horizontal_rule(),
                widget::column::with_children(vec![
                    widget::container(design::popover_section_label("Reasoning effort"))
                        .padding([0.0, design::POPOVER_ROW_INSET_X])
                        .into(),
                    effort,
                    widget::container(
                        field::compact_toggle(self.fast_mode)
                            .label("Fast mode".to_owned())
                            .width(Length::Fill)
                            .on_toggle(GalleryMessage::FastMode),
                    )
                    .padding([space::XXS, design::POPOVER_ROW_INSET_X])
                    .into(),
                ])
                .spacing(space::S)
                .padding([space::XXS, 0.0])
                .into(),
            ])
            .spacing(space::S)
            .width(design::MODEL_POPUP_WIDTH),
        )
        .padding(space::XS + space::XXS)
        .class(design::elevated());

        specimen("1. Model Picker Popover", card.into())
    }

    fn permissions_popover_specimen(&self) -> Element<'_, GalleryMessage> {
        let header = widget::container(
            widget::row::with_children(vec![
                design::heading("Permissions").width(Length::Fill).into(),
                super::icon_button(Icon::Close, "Close permissions")
                    .compact()
                    .on_press(GalleryMessage::Noop)
                    .tone(Tone::Themed(design::muted_icon_color))
                    .into(),
            ])
            .align_y(Alignment::Center),
        )
        .padding(iced::Padding {
            top: space::XXS,
            right: space::XXS,
            bottom: 0.0,
            left: design::POPOVER_ROW_INSET_X,
        });

        let tabs = segmented_full_width(
            ["Mode", "Rules", "Auto context"]
                .into_iter()
                .enumerate()
                .map(|(index, label)| {
                    Segment::new(label, self.permissions_tab == index)
                        .on_press(GalleryMessage::PermissionsTab(index))
                })
                .collect(),
            false,
        );

        let modes: Vec<Element<'_, GalleryMessage>> = PERMISSION_MODES
            .iter()
            .enumerate()
            .map(|(index, (title, desc))| {
                option_row(*title)
                    .description(*desc)
                    .selected(self.selected_permission_mode == index)
                    .on_press(GalleryMessage::SelectPermissionMode(index))
                    .into()
            })
            .collect();

        let card = widget::container(
            widget::column::with_children(vec![
                header.into(),
                tabs,
                widget::container(design::popover_section_label("Permission mode"))
                    .padding(iced::Padding {
                        top: space::XXS,
                        right: design::POPOVER_ROW_INSET_X,
                        bottom: 0.0,
                        left: design::POPOVER_ROW_INSET_X,
                    })
                    .into(),
                widget::column::with_children(modes)
                    .spacing(design::POPOVER_ROW_GAP)
                    .into(),
            ])
            .spacing(design::POPOVER_SECTION_GAP)
            .width(design::PERMISSIONS_POPOVER_WIDTH),
        )
        .padding(space::XS + space::XXS)
        .class(design::elevated());

        specimen("2. Permissions Popover", card.into())
    }

    fn sort_dropdown_specimen(&self) -> Element<'_, GalleryMessage> {
        let interactive = field::select(
            &SORT_OPTIONS[..],
            Some(self.sort_order),
            GalleryMessage::SelectSort,
        );

        let menu_preview = widget::container(
            widget::column::with_children(
                SORT_OPTIONS
                    .iter()
                    .enumerate()
                    .map(|(index, label)| {
                        option_row(*label)
                            .selected(self.sort_order == index)
                            .on_press(GalleryMessage::SelectSort(index))
                            .into()
                    })
                    .collect::<Vec<_>>(),
            )
            .spacing(design::POPOVER_ROW_GAP)
            .width(220.0),
        )
        .padding(design::POPOVER_INSET)
        .class(design::elevated());

        specimen(
            "3. Select Control & Elevated Menu",
            widget::column::with_children(vec![interactive.into(), menu_preview.into()])
                .spacing(space::XS)
                .into(),
        )
    }

    fn provider_tabs_specimen(&self) -> Element<'_, GalleryMessage> {
        let tabs = segmented_tabs(
            [
                ("All", "11"),
                ("Claude Code", "7"),
                ("Codex", "2"),
                ("Antigravity", "2"),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (label, count))| {
                Segment::new(label, self.provider_filter == index)
                    .count(count)
                    .on_press(GalleryMessage::ProviderFilter(index))
            })
            .collect(),
        );

        let range = segmented_compact(
            ["1W", "1M", "3M"]
                .into_iter()
                .enumerate()
                .map(|(index, label)| {
                    Segment::new(label, self.chart_range == index)
                        .on_press(GalleryMessage::ChartRange(index))
                })
                .collect(),
        );

        let pane_tabs = view_tabs(
            [
                ("Conversation", Some("12")),
                ("Commits", Some("3")),
                ("Files changed", Some("27")),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (label, count))| ViewTab {
                label: label.into(),
                description: label.into(),
                count: count.map(|c| (c.into(), CountTone::Neutral)),
                selected: self.view_tab == index,
                id: None,
                on_press: Some(GalleryMessage::ViewTab(index)),
            })
            .collect(),
            false,
        );

        specimen(
            "4. Provider Filter Tabs, Compact Segments & View Tabs",
            widget::column::with_children(vec![tabs, range, pane_tabs])
                .spacing(space::M)
                .into(),
        )
    }

    fn controls_matrix_specimen(&self) -> Element<'_, GalleryMessage> {
        let buttons = widget::row::with_children(vec![
            button::primary("Primary")
                .on_press(GalleryMessage::Noop)
                .into(),
            button::secondary("Secondary")
                .on_press(GalleryMessage::Noop)
                .into(),
            button::destructive("Delete")
                .on_press(GalleryMessage::Noop)
                .into(),
            button::quiet("Quiet").on_press(GalleryMessage::Noop).into(),
            button::secondary("Disabled").into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center);

        let toggles = widget::row::with_children(vec![
            field::checkbox(self.checkbox_on)
                .label("Checkbox")
                .on_toggle(GalleryMessage::Checkbox)
                .into(),
            field::compact_toggle(self.toggle_on)
                .label("Compact toggle".to_owned())
                .on_toggle(GalleryMessage::Toggle)
                .into(),
            badge("Open", Tone::Themed(design::success_color)),
            badge("Warning", Tone::Themed(design::warning_color)),
            count_badge("11", CountTone::Selected),
            count_badge("7", CountTone::Neutral),
        ])
        .spacing(space::M)
        .align_y(Alignment::Center);

        specimen(
            "5. Buttons, Badges & Form Controls",
            widget::column::with_children(vec![buttons.into(), toggles.into()])
                .spacing(space::M)
                .into(),
        )
    }
}

fn specimen<'a>(title: &'a str, body: Element<'a, GalleryMessage>) -> Element<'a, GalleryMessage> {
    widget::column::with_children(vec![design::popover_section_label(title).into(), body])
        .spacing(space::S)
        .into()
}

#[derive(Debug, Clone)]
pub enum GalleryMessage {
    Theme(AppTheme),
    ModelQuery(String),
    SelectModel(usize),
    SelectEffort(usize),
    FastMode(bool),
    PermissionsTab(usize),
    SelectPermissionMode(usize),
    SelectSort(usize),
    ProviderFilter(usize),
    ChartRange(usize),
    ViewTab(usize),
    Checkbox(bool),
    Toggle(bool),
    Noop,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use cosmic::iced::{
        Size,
        advanced::{layout, widget::Tree},
    };

    #[test]
    fn gallery_lays_out_cleanly_and_handles_interactions() {
        let mut state = GalleryState::default();
        state.update(GalleryMessage::SelectModel(2));
        state.update(GalleryMessage::SelectEffort(3));
        state.update(GalleryMessage::SelectPermissionMode(1));
        state.update(GalleryMessage::SelectSort(2));
        state.update(GalleryMessage::ProviderFilter(1));
        assert_eq!(state.selected_model, 2);
        assert_eq!(state.selected_effort, 3);
        assert_eq!(state.selected_permission_mode, 1);
        assert_eq!(state.sort_order, 2);
        assert_eq!(state.provider_filter, 1);

        let renderer = headless_renderer();
        let mut element = state.view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(1400.0, 900.0)),
        );
        assert!(node.size().width > 0.0 && node.size().height > 0.0);
    }
}
