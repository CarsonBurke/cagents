//! The shell's own controls, composed from the tokens in [`crate::design`].

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod accessibility_probe;
pub mod accessible_bounds;
pub mod button;
mod checkbox;
pub use checkbox::{CheckState, Checkbox};
mod choice_radio;
pub use choice_radio::{CHOICE_RADIO_WIDTH, Choice, choice_radio};
mod common_action;
pub use common_action::CommonAction;
mod corner_actions;
pub use corner_actions::{Fade, Resting, corner_actions};
mod culled_column;
mod decorative;
pub use culled_column::{CulledColumn, RowPlaces, culled_column, keep_in_place};
pub use decorative::decorative;
mod display;
mod editable;
mod fade_text;
pub use fade_text::{FadeEdge, FadeText, Stretch, fade_text, file_label, file_name_room};
pub mod field;
mod find_options;
mod first_fit;
pub(crate) use fade_text::fill_faded;
pub use first_fit::first_fit;
mod shedding;
pub use shedding::{Shedding, at_level, shedding, shown_at};
pub mod gallery;
pub use find_options::{FindOption, find_options};
mod gauge;
pub mod hover_reveal;
mod icon;
mod icon_button;
pub mod keyboard_scroll;
mod labeled_controls;
mod labelled;
mod leading;
mod list_row;
mod menu_focus;
pub mod multi_select;
mod named_group;
pub use menu_focus::pointer_moves_focus;
pub use pointed::pointed;
pub mod listbox;
mod option_mark;
pub use option_mark::option_mark;
pub mod option_row;
mod owned;
mod page;
pub use page::{
    COMPACT_PAGE_WIDTH, PAGE_WIDTH, TABLE_PAGE_WIDTH, page_column, page_gutter, page_top,
};
mod pane_toolbar;
mod placeholder;
mod pointed;
mod popover;
mod pull_request_state;
mod qr_code;
pub use qr_code::{QrMatrix, qr_code};
mod reserved;
mod responsive;
mod row_end;
pub use row_end::{RowEnd, RowFill, row_end};
mod row_mark;
pub use row_mark::{MarkSweep, RowMark, SweptMarks, mark_sweep, row_mark};
pub mod segmented;
pub mod select;
mod shrinkable;
mod split_line;
pub use split_line::{SplitLine, split_line};
mod tabs;
mod trailing;
pub use trailing::{trailing, trailing_apart, trailing_keeping, trailing_yielding};
mod usage_chart;
pub use usage_chart::{UsageChartData, usage_chart};
mod yielding;
pub use crate::moment::{Calendar, Recent, recorded_ms, timestamp_ms};
pub use yielding::{yielding, yielding_to};

pub use display::{
    COUNT_BADGE_HEIGHT, CountShape, CountTone, MONOGRAM, badge, bounded_badge, change_counts,
    comment_card, count_badge, count_badge_width_bound, count_pill, display_path,
    filter_count_badge, home_folder, monogram, on_accent_color, path_from_home, sentence,
    time_caption,
};
#[cfg(any(test, feature = "test-support"))]
pub use gauge::activity_animates;
pub use gauge::{
    RadialGaugeCache, activity_spinner, animate_activity, budget_bar, budget_radial,
    budget_radial_toned, indeterminate_progress_bar, unknown_radial,
};
pub use icon::{
    APPLICATION_ICON_SIZE, Icon, application_window_icon, ceditor_icon, ceditor_window_icon,
    passive_icon, project_icon, provider_artwork, provider_icon, tinted_icon,
};
pub(crate) use icon_button::chosen_ring;
pub use icon_button::{
    FOCUS_RING_REACH, IconButton, activity_button, control_style, counted, floating_control_style,
    focus_ring, focus_ring_within, hover_fill, icon_button, inline_segmented_controls,
    media_control_style, outlined_control_style, pressed_fill, ring_clip, segmented_controls,
    selected_fill, sunken_control_style, toolbar_actions,
};
pub use labeled_controls::labeled_controls;
pub use labelled::{labelled, spoken};
pub use leading::{among_rows, empty_icon_slot, file_line, icon_slot, leading, on_label_column};
pub use list_row::{ListRow, list_row, row_button, row_label};
pub use multi_select::{
    Changed, Chosen, MultiOption, MultiSelect, MultiSelectAction, MultiSelectState, multi_select,
};
pub use named_group::{Answers, named_group};
pub use option_row::{OptionRow, inline_tag, option_check, option_row, option_row_style};
pub use owned::owned;
pub use pane_toolbar::{PaneToolbar, field_toolbar, pane_toolbar};
pub use placeholder::{Placeholder, open_folder, placeholder};
pub(crate) use popover::SCROLLING_PADDING;
#[cfg(any(test, feature = "test-support"))]
pub use popover::focuses;
pub use popover::is_escape;
pub use popover::popover_scope;
pub(crate) use popover::whole_pixel_surface;
pub use popover::{
    Close, FocusStep, InWindow, MenuItem, SCROLLING_FRAME, Steer, choice_mark, dialog_in_window,
    enter_popover, escape_dismisses, focus_and_reveal, focus_from, focus_within, focused_control,
    keep_keyboard, menu_anchor, menu_choice, menu_divider, menu_frame, menu_frame_size, menu_item,
    menu_rows, overlay_surface, popover, popover_choice, popover_item, popover_item_noted,
    popover_item_unavailable, popover_list, popover_menu, popover_part, popover_parts,
    popover_parts_width, popover_scroll, popover_surface, return_focus, reveal_at_top,
    reveal_near_top, scrolling_popover, scrolling_popover_surface, scrolling_popover_width,
    scrolling_width, surface_overlay_anchor, surface_popover, take_left,
};
pub use pull_request_state::{
    CLOSED_HOLDS_FOR_MS, ChecksSummary, HeadMark, Holds, OPEN_HOLDS_FOR_MS, ReferenceKind,
    ReferenceState, UNPULLED_LABEL, UNPUSHED_LABEL, WorktreePullRequestState, check_state_glyph,
    check_state_label, check_state_look, checks_glyph, named_reference_state_glyph,
    pull_request_review_glyph, pull_request_state_glyph, reference_state_glyph,
    reference_state_words, review_label, review_look, uncommitted_glyph, uncommitted_label,
    unpulled_glyph, unpushed_glyph,
};
pub use reserved::{reserved, reserving, reserving_width};
pub use responsive::{responsive, responsive_reading};
pub use segmented::{
    Segment, segment_button_style, segmented_compact, segmented_full_width, segmented_tabs,
    segmented_track_style,
};
pub use select::Select;
pub use shrinkable::shrinkable;
pub use tabs::{ViewTab, nested_view_tabs, pill_tabs, view_tab_height, view_tabs};
