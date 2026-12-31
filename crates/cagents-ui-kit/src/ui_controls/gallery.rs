//! Native Component Gallery for visual inspection and regression checks of
//! shared shell primitives across dark and light themes.
//!
//! Launches directly through `cagents-ui --component-gallery` (with optional
//! `--theme <catppuccin_mocha|catppuccin_latte|dark|light>`).

use cosmic::{
    Element,
    iced::{
        self, Alignment, Length, Rectangle, Size,
        advanced::{Layout, Widget, layout, mouse, renderer, widget::Tree},
    },
    widget,
};

use crate::{
    design::{self, Tone, space},
    interaction,
    settings::AppTheme,
    settings_widgets,
};

use super::{
    CheckState, Chosen, CountTone, Icon, MarkSweep, MultiOption, MultiSelectAction,
    MultiSelectState, Segment, ViewTab, badge, button,
    checkbox::tile::{self, Access, Look, Motion, Place, Pointer},
    count_badge, field,
    hover_reveal::{self, Region},
    mark_sweep, multi_select, option_row, option_row_style, row_mark, segmented_compact,
    segmented_full_width, segmented_tabs, view_tabs,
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
    ("Auto", "Claude checks each action and blocks risky ones"),
    ("Plan", "Explore and plan before making changes"),
    (
        "Allowed actions only",
        "Block actions that are not already allowed. Claude Code calls it Don't ask",
    ),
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
/// The surfaces a checkbox is set on.
const CHECKBOX_SURFACES: [(&str, fn(&cosmic::Theme) -> iced::Color); 7] = [
    ("Pane", design::base),
    ("Raised", design::raised),
    ("Sunken", design::sunken),
    ("Popover", design::floating_fill),
    ("Dialog", design::dialog_base),
    ("Accent wash", design::accent_wash),
    ("Current row", |theme| design::current_row_fill(theme, 0.0)),
];
/// Every way a checkbox is drawn: what can be done with it, where the pointer
/// is, whether the keyboard is on it, and whether it is quiet.
const CHECKBOX_POSES: [(&str, Access, Pointer, bool, bool); 6] = [
    ("Rest", Access::Ready, Pointer::Away, false, false),
    ("Hovered", Access::Ready, Pointer::Over, false, false),
    ("Pressed", Access::Ready, Pointer::Down, false, false),
    ("Focused", Access::Ready, Pointer::Away, true, false),
    ("Disabled", Access::Disabled, Pointer::Away, false, false),
    ("Quiet", Access::ReadOnly, Pointer::Away, false, true),
];
const CHECKBOX_LABELS: [&str; 2] = [
    "Delete worktrees",
    "Remember this choice for every candidate in the project until it is turned off in Settings",
];
/// The rows of a list that are selected by their marks: a row's own glyph, its
/// title and the line under it.
const MARKED_ROWS: [(Icon, &str, &str); 5] = [
    (
        Icon::PullRequest,
        "Keep the reader's place when a diff reloads",
        "Checks passing",
    ),
    (
        Icon::Branch,
        "Cache font metrics between frames",
        "3 files changed",
    ),
    (
        Icon::DraftPullRequest,
        "Start a search with a slash",
        "Draft",
    ),
    (
        Icon::Branch,
        "Read the settings once at startup",
        "1 file changed",
    ),
    (Icon::MergedPullRequest, "Name every icon button", "Merged"),
];

/// The settings that a multi-select is shown in: what each is called, what its
/// list holds, how many of it there are, and whether the first is always
/// chosen.
const MULTI_SELECTS: [(&str, &str, usize, bool); 5] = [
    ("All", "Every device", 4, true),
    ("Some", "Devices chosen one by one", 4, true),
    ("None", "Its placeholder", 4, false),
    ("More than fit", "With a search, over seven", 12, true),
    ("Two hundred", "Only the rows in view are built", 200, true),
];
/// The setting that is shown again in a narrow column.
const NARROW_MULTI_SELECT: usize = MULTI_SELECTS.len();
const DEVICE_NAMES: [&str; 12] = [
    "desk",
    "laptop",
    "media-box",
    "studio",
    "build-server",
    "garage-pi",
    "kitchen-tablet",
    "office-workstation",
    "render-node",
    "spare-laptop",
    "test-bench",
    "travel-laptop",
];

fn devices(count: usize, keeps_first: bool) -> Vec<MultiOption<usize>> {
    (0..count)
        .map(|index| {
            let name = DEVICE_NAMES
                .get(index)
                .map_or_else(|| format!("runner-{index}"), |name| (*name).to_owned());
            let device = MultiOption::new(index, name);
            match index {
                0 if keeps_first => device.icon(Icon::Display).note("This computer").fixed(),
                0 => device.icon(Icon::Display).note("This computer"),
                2 => device.icon(Icon::Server).note("Needs an update"),
                _ => device.icon(Icon::Server),
            }
        })
        .collect()
}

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
    pub checked: [bool; CHECKBOX_LABELS.len()],
    pub marked: [bool; MARKED_ROWS.len()],
    /// While a drag goes down the marks: the row it began on, whether it
    /// marks rows or clears them, and how they were before it.
    mark_drag: Option<(usize, bool, [bool; MARKED_ROWS.len()])>,
    pub toggle_on: bool,
    /// Each of [`MULTI_SELECTS`], then the narrow one.
    multi_selects: [(MultiSelectState<usize>, Chosen<usize>); NARROW_MULTI_SELECT + 1],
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
            checked: [true, false],
            marked: [false, true, false, false, false],
            mark_drag: None,
            toggle_on: true,
            multi_selects: [
                Chosen::All,
                Chosen::These(vec![0, 1]),
                Chosen::These(Vec::new()),
                Chosen::These((0..9).collect()),
                Chosen::These(vec![0, 40]),
                Chosen::These((0..9).collect()),
            ]
            .map(|chosen| (MultiSelectState::default(), chosen)),
        }
    }

    /// Answers `message`; the task moves the keyboard and scrolls with it.
    pub fn update(&mut self, message: GalleryMessage) -> iced::Task<GalleryMessage> {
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
            GalleryMessage::Check(index, on) => self.checked[index] = on,
            GalleryMessage::CheckAll(on) => self.checked = [on; CHECKBOX_LABELS.len()],
            GalleryMessage::Mark(row) => {
                let marks = !self.marked[row];
                self.mark_drag = Some((row, marks, self.marked));
                self.marked[row] = marks;
            }
            GalleryMessage::MarkTo(row) => {
                if let Some((from, marks, before)) = self.mark_drag {
                    self.marked = before;
                    self.marked[from.min(row)..=from.max(row)].fill(marks);
                }
            }
            GalleryMessage::MarksEnd => self.mark_drag = None,
            GalleryMessage::MarkAll => {
                self.marked = [self.marked.contains(&false); MARKED_ROWS.len()];
            }
            GalleryMessage::Toggle(on) => self.toggle_on = on,
            GalleryMessage::MultiSelect(index, action) => {
                let (state, chosen) = &mut self.multi_selects[index];
                return state.update(action, chosen).1;
            }
            GalleryMessage::Noop => {}
        }
        iced::Task::none()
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

        let page = widget::scrollable(
            widget::container(
                widget::column::with_children(vec![
                    header.into(),
                    top_row.into(),
                    self.multi_select_specimen(),
                    self.checkbox_specimen(),
                    self.row_mark_specimen(),
                ])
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
        .height(Length::Fill);
        interaction::notes_input(page)
    }

    /// Multi-selects as Settings shows them, live.
    fn multi_select_specimen(&self) -> Element<'_, GalleryMessage> {
        let setting = |index: usize,
                       (label, detail, count, keeps_first): (
            &'static str,
            &'static str,
            usize,
            bool,
        )| {
            let (state, chosen) = &self.multi_selects[index];
            let control = multi_select(
                format!("gallery.multi.{index}"),
                label,
                devices(count, keeps_first),
                chosen,
            )
            .every("Every device", Some(Icon::Grid))
            .placeholder("No devices")
            .search("Find a device")
            .footer("Requests and recent messages from other devices are sent to this computer.")
            .view(state)
            .map(move |action| GalleryMessage::MultiSelect(index, action));
            settings_widgets::field(label, detail, control)
        };
        let group = |settings| {
            settings_widgets::group("", "", settings)
                .view("", "")
                .unwrap_or_else(|| widget::Space::new().into())
        };
        let wide = MULTI_SELECTS
            .into_iter()
            .enumerate()
            .map(|(index, shown)| setting(index, shown))
            .collect();
        specimen(
            "6. Multi-select",
            widget::row::with_children(vec![
                widget::container(group(wide)).width(Length::Fill).into(),
                widget::container(group(vec![setting(
                    NARROW_MULTI_SELECT,
                    ("Narrow", "", DEVICE_NAMES.len(), true),
                )]))
                .width(260.0)
                .into(),
            ])
            .spacing(space::XL)
            .into(),
        )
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
                        field::toggle(self.fast_mode)
                            .label("Fast mode".to_owned())
                            .text_size(design::text_description())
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
            top: space::S,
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
                widget::container(design::popover_section_label("Permissions"))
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
            field::toggle(self.toggle_on)
                .label("Switch".to_owned())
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

    fn checkbox_specimen(&self) -> Element<'_, GalleryMessage> {
        const NAME_WIDTH: f32 = 88.0;
        const TILE_GAP: f32 = space::S;
        const POSE_WIDTH: f32 = 3.0 * tile::SIZE + 2.0 * TILE_GAP;

        let poses = widget::row::with_children(
            std::iter::once(widget::Space::new().width(Length::Fixed(NAME_WIDTH)).into())
                .chain(CHECKBOX_POSES.iter().map(|(name, ..)| {
                    design::caption(*name)
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .width(Length::Fixed(POSE_WIDTH))
                        .into()
                }))
                .collect::<Vec<Element<'_, GalleryMessage>>>(),
        )
        .spacing(space::XL)
        .padding([0.0, space::M]);
        let surfaces = CHECKBOX_SURFACES.iter().map(|(name, fill)| {
            let mut tiles: Vec<Element<'_, GalleryMessage>> = vec![
                design::caption(*name)
                    .width(Length::Fixed(NAME_WIDTH))
                    .into(),
            ];
            tiles.extend(
                CHECKBOX_POSES
                    .iter()
                    .map(|(_, access, pointer, focused, quiet)| {
                        let states = [
                            CheckState::Unchecked,
                            CheckState::Mixed,
                            CheckState::Checked,
                        ];
                        let states = states.map(|state| {
                            Element::<'_, GalleryMessage>::new(PosedTile {
                                look: Look {
                                    state,
                                    access: *access,
                                    pointer: *pointer,
                                    quiet: *quiet,
                                },
                                focused: *focused,
                            })
                        });
                        Element::<'_, GalleryMessage>::from(
                            widget::row::with_children(states).spacing(TILE_GAP),
                        )
                    }),
            );
            Element::<'_, GalleryMessage>::from(
                widget::container(
                    widget::row::with_children(tiles)
                        .spacing(space::XL)
                        .align_y(Alignment::Center),
                )
                .padding([space::S, space::M])
                .class(design::surface(Some(*fill), [design::RADIUS_S; 4], false)),
            )
        });
        let mut matrix: Vec<Element<'_, GalleryMessage>> = vec![poses.into()];
        matrix.extend(surfaces);
        let matrix = widget::column::with_children(matrix).spacing(space::XXS);

        let checked = self.checked.iter().filter(|checked| **checked).count();
        let choices = CHECKBOX_LABELS.iter().zip(self.checked).enumerate().map(
            |(index, (label, checked))| {
                Element::<'_, GalleryMessage>::from(
                    field::checkbox(checked)
                        .label(*label)
                        .on_toggle(move |checked| GalleryMessage::Check(index, checked)),
                )
            },
        );
        let live = widget::column::with_children(vec![
            field::checkbox(CheckState::of(checked, self.checked.len()))
                .label("All of these")
                .on_toggle(GalleryMessage::CheckAll)
                .into(),
            widget::column::with_children(choices)
                .spacing(space::S)
                .padding(iced::Padding::ZERO.left(tile::SIZE + space::S))
                .into(),
            field::checkbox(self.checkbox_on).label("Disabled").into(),
            field::checkbox(self.checkbox_on)
                .label("Caption")
                .caption()
                .on_toggle(GalleryMessage::Checkbox)
                .into(),
            widget::row::with_children(vec![
                design::body("Without a label of its own").into(),
                field::checkbox(self.checkbox_on)
                    .name("Without a label of its own")
                    .on_toggle(GalleryMessage::Checkbox)
                    .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into(),
        ])
        .spacing(space::S)
        .width(Length::Fixed(320.0));

        specimen(
            "7. Checkboxes",
            widget::row::with_children(vec![matrix.into(), live.into()])
                .spacing(space::XL * 2.0)
                .into(),
        )
    }

    fn row_mark_specimen(&self) -> Element<'_, GalleryMessage> {
        const ROW_INSET: f32 = space::XS + space::XXS;
        const FIRST_LINE: f32 = ROW_INSET + design::LINE_BODY / 2.0;
        const SECOND_LINE: f32 = ROW_INSET + design::LINE_BODY + design::LINE_CAPTION / 2.0;

        let marked = self.marked.iter().filter(|marked| **marked).count();
        let picture = widget::container(design::caption("C"))
            .center(Length::Fixed(20.0))
            .class(design::surface(
                Some(design::accent_wash),
                [design::RADIUS_XS; 4],
                false,
            ));
        let over = Region::new();
        let header = widget::row::with_children(vec![
            row_mark(
                CheckState::of(marked, MARKED_ROWS.len()),
                "Select the group",
            )
            .width(design::list::label_offset())
            .region(&over)
            .shown(marked > 0)
            .on_press(GalleryMessage::MarkAll)
            .into(),
            picture.into(),
            widget::Space::new().width(space::S).into(),
            design::body("A group").width(Length::Fill).into(),
            design::caption(format!("{marked} of {}", MARKED_ROWS.len()))
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        ])
        .align_y(Alignment::Center)
        .padding(iced::Padding::ZERO.right(design::list::INSET))
        .height(Length::Fixed(design::ROW_HEIGHT));

        let sweep = MarkSweep::new();
        let rows = MARKED_ROWS
            .iter()
            .enumerate()
            .map(|(index, (glyph, title, line))| {
                let region = Region::new();
                let mark = row_mark(self.marked[index], format!("Select {title}"))
                    .width(design::list::label_offset())
                    .beneath(
                        glyph.handle().icon().size(design::ROW_ICON_SIZE),
                        FIRST_LINE,
                        SECOND_LINE,
                    )
                    .region(&region)
                    .shown(marked > 0)
                    .on_press(GalleryMessage::Mark(index))
                    .sweep(&sweep, GalleryMessage::MarkTo(index));
                let lines = widget::column::with_children(vec![
                    design::body(*title).into(),
                    design::caption(*line)
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                ])
                .padding([ROW_INSET, 0.0])
                .width(Length::Fill);
                let row = widget::button::custom(widget::row::with_children(vec![
                    mark.into(),
                    lines.into(),
                ]))
                .name(*title)
                .class(option_row_style(self.marked[index]))
                .padding(0)
                .width(Length::Fill)
                .height(Length::Fixed(design::PULL_REQUEST_BROWSER_ROW_HEIGHT))
                .on_press(GalleryMessage::Noop);
                hover_reveal::region(row, &region)
            });
        let list = widget::column::with_children(rows);

        specimen(
            "8. Row Marks",
            widget::column::with_children(vec![
                hover_reveal::region(header, &over),
                mark_sweep(list, &sweep)
                    .on_end(GalleryMessage::MarksEnd)
                    .into(),
            ])
            .width(Length::Fixed(360.0))
            .into(),
        )
    }
}

/// A checkbox's tile held in one look, whatever the pointer and the keyboard
/// are doing.
struct PosedTile {
    look: Look,
    focused: bool,
}

impl<Message> Widget<Message, cosmic::Theme, cosmic::Renderer> for PosedTile {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(tile::SIZE), Length::Fixed(tile::SIZE))
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &cosmic::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::atomic(limits, tile::SIZE, tile::SIZE)
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut cosmic::Renderer,
        theme: &cosmic::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        tile::draw(
            renderer,
            theme,
            Place {
                bounds: layout.bounds(),
                offset: layout.virtual_offset(),
                scale: style.scale_factor as f32,
            },
            self.look,
            &Motion::default(),
            self.focused,
            viewport,
        );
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
    Check(usize, bool),
    CheckAll(bool),
    /// A press on a row's mark, and the row a drag from it has come to.
    Mark(usize),
    MarkTo(usize),
    MarksEnd,
    MarkAll,
    Toggle(bool),
    /// An action of one of the multi-selects.
    MultiSelect(usize, MultiSelectAction<usize>),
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
        drop(state.update(GalleryMessage::SelectModel(2)));
        drop(state.update(GalleryMessage::SelectEffort(3)));
        drop(state.update(GalleryMessage::SelectPermissionMode(1)));
        drop(state.update(GalleryMessage::SelectSort(2)));
        drop(state.update(GalleryMessage::ProviderFilter(1)));
        assert_eq!(state.selected_model, 2);
        assert_eq!(state.selected_effort, 3);
        assert_eq!(state.selected_permission_mode, 1);
        assert_eq!(state.sort_order, 2);
        assert_eq!(state.provider_filter, 1);
        drop(state.update(GalleryMessage::CheckAll(true)));
        drop(state.update(GalleryMessage::Check(0, false)));
        assert_eq!(state.checked, [false, true]);
        // A drag back past where it began marks only what lies between.
        drop(state.update(GalleryMessage::Mark(2)));
        drop(state.update(GalleryMessage::MarkTo(4)));
        assert_eq!(state.marked, [false, true, true, true, true]);
        drop(state.update(GalleryMessage::MarkTo(0)));
        assert_eq!(state.marked, [true, true, true, false, false]);
        drop(state.update(GalleryMessage::MarksEnd));
        drop(state.update(GalleryMessage::MarkTo(4)));
        assert_eq!(state.marked, [true, true, true, false, false]);
        drop(state.update(GalleryMessage::MarkAll));
        assert_eq!(state.marked, [true; MARKED_ROWS.len()]);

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
