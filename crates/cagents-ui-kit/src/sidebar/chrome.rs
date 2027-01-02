use super::*;
use crate::design::Pointer;

/// A child that comes and goes shifts every sibling behind it, and iced
/// reconciles a child carrying a custom widget name at the index that name held
/// last frame while leaving the tree at its new index alone — so a named
/// control that moved downcasts a foreign sibling's state and panics. Mounting
/// the optional child as a permanent, sometimes-empty slot pins every index
/// behind it. An empty column has no size of its own, so an unused slot costs
/// only the enclosing container's spacing.
pub(super) fn slot<'a>(
    children: impl IntoIterator<Item = Element<'a, SidebarAction>>,
) -> Element<'a, SidebarAction> {
    widget::column::with_children(children)
        .spacing(space::XS)
        .into()
}

/// `content`, at least `width` wide: narrower content sits at `align` inside
/// that width, and wider content widens it towards the row's label, which
/// gives way rather than being painted over.
pub(super) fn at_least<'a>(
    content: Element<'a, SidebarAction>,
    width: f32,
    align: Alignment,
) -> Element<'a, SidebarAction> {
    widget::column::with_children(vec![
        widget::Space::new().width(Length::Fixed(width)).into(),
        content,
    ])
    .align_x(align)
    .into()
}

/// `action`, or nothing at all while a dialog is on screen.
///
/// The dialog is an overlay, so the reasons [`view`] gives apply to every
/// command this pane draws, not only to the resize handle: the pane keeps the
/// focus it held when the dialog opened, a keystroke the overlay does not
/// consume still reaches the base tree, and libcosmic's modal popover captures
/// pointer and touch but leaves the accessibility action path alone - a
/// `Click` request addressed to a button behind the dialog reaches it
/// untouched. The panel's commands stage, unstage, discard, commit and push, so
/// the one that must not fire from behind a dialog is exactly the one that
/// would be hardest to undo.
///
/// Withholding the message is the whole of standing a command down. A libcosmic
/// button with no `on_press` publishes nothing for a bare `Enter`, nothing for
/// an accessibility `Click`, reports itself disabled to assistive technologies,
/// and paints disabled - and it keeps its place in the layout and in the
/// accessibility tree, so no index and no name moves while the dialog is up.
pub(super) fn gated(action: SidebarAction, modal_open: bool) -> Option<SidebarAction> {
    (!modal_open).then_some(action)
}

/// Neutral text, transparent rows, and restrained pointer/keyboard feedback.
pub fn sidebar_button_style(selected: bool) -> theme::Button {
    row_button_style::<true, false, false>(selected)
}

/// A header that pins to the top of its list: as [`sidebar_button_style`],
/// with the keyboard's ring inside the row. Not for a row that shows its
/// commands over its own end, which would cover the ring there.
pub fn pinning_row_style(selected: bool) -> theme::Button {
    row_button_style::<true, false, true>(selected)
}

/// A row of a list whose keys come from elsewhere, such as the command
/// palette's from its search field: the `current` row is the one Enter takes,
/// filled as chosen. The pointer's row takes no fill of its own, so the two
/// can't be mistaken for each other; where choosing is all a row is for, the
/// pointer moves the current row instead.
pub fn navigation_row_style(current: bool) -> theme::Button {
    row_button_style::<false, false, false>(current)
}

/// A row of a menu or of a picker's list: the row the keyboard is on, the
/// one Enter takes, is filled as chosen.
///
/// A menu's current choice has a check mark instead of a fill, so the fill
/// has nothing to be mistaken for: the row the keyboard is on is the one
/// Enter takes, as the row under the pointer is the one a click takes, and it
/// stands out by its fill alone, as in a native menu, rather than by the
/// focus ring a control elsewhere takes. A high-contrast theme, which asks
/// for edges at full strength, rings the row as well. Pair the rows with
/// [`crate::ui_controls::pointer_moves_focus`] so the pointer moves the
/// keyboard's row and only one row is ever filled.
pub fn menu_row_style() -> theme::Button {
    row_button_style::<true, true, false>(false)
}

/// Inset navigation fills use the theme radius; project labels remain plain
/// on hover. `MENU` fills the row the keyboard is on rather than ringing it:
/// see [`menu_row_style`]. `PINS` draws its edges inside it: see
/// [`pinning_row_style`].
pub(super) fn row_button_style<const HOVER: bool, const MENU: bool, const PINS: bool>(
    selected: bool,
) -> theme::Button {
    fn appearance(
        theme: &cosmic::Theme,
        focused: bool,
        selected: bool,
        pointer: Pointer,
        disabled: bool,
        menu: bool,
        pins: bool,
    ) -> button::Style {
        let mut style = button::Style::new();
        let foreground: cosmic::iced::Color = theme.current_container().on.into();
        let mut text = foreground;
        if disabled {
            text.a *= 0.5;
        }
        let keyboard_focused = focused && !crate::interaction::pointer_pressed_last();
        // A menu's keyboard row is its current row, filled as a selection.
        let selected = selected || (menu && focused && !disabled);
        style.text_color = Some(text);
        style.icon_color = Some(if selected || keyboard_focused {
            text
        } else {
            design::muted_icon_color(theme)
        });
        style.border_radius = theme.cosmic().corner_radii.radius_s.into();
        let fill = if disabled {
            (selected || pointer != Pointer::Away).then(|| foreground.scale_alpha(0.04))
        } else {
            design::highlight(theme, selected, pointer)
        };
        style.background = fill.map(cosmic::iced::Background::Color);
        if selected && !disabled {
            style = crate::ui_controls::chosen_ring(style, pins, theme);
        }
        // Keyboard focus rings a navigation row; a fill would read as hover
        // or as a second selection. A menu's row is filled instead, and
        // ringed only where the theme asks for full-strength edges.
        let ring = focused && (!menu || theme.cosmic().is_high_contrast);
        if pins {
            crate::ui_controls::focus_ring_within(style, ring, theme)
        } else {
            crate::ui_controls::focus_ring(style, ring, theme)
        }
    }
    // Noncapturing closures keep the boxed callbacks allocation-free for the
    // hundreds of file rows rebuilt on terminal wakes.
    fn class<const SELECTED: bool, const HOVER: bool, const MENU: bool, const PINS: bool>()
    -> theme::Button {
        theme::Button::Custom {
            active: Box::new(|focused, theme| {
                appearance(theme, focused, SELECTED, Pointer::Away, false, MENU, PINS)
            }),
            disabled: Box::new(|theme| {
                appearance(theme, false, SELECTED, Pointer::Away, true, MENU, PINS)
            }),
            // In a menu the pointer over the keyboard's row adds nothing:
            // the two are one row, and stacking the fills would make a row
            // the pointer moved the keyboard to stronger than one it stepped
            // to. On an unselected navigation row, keyboard focus already
            // supplies the stronger neutral fill, so hover does not stack
            // underneath it.
            hovered: Box::new(|focused, theme| {
                let keyboard_fill =
                    !SELECTED && !MENU && focused && !crate::interaction::pointer_pressed_last();
                appearance(
                    theme,
                    focused,
                    SELECTED,
                    if HOVER && !(MENU && focused) && !keyboard_fill {
                        Pointer::Over
                    } else {
                        Pointer::Away
                    },
                    false,
                    MENU,
                    PINS,
                )
            }),
            pressed: Box::new(|focused, theme| {
                appearance(
                    theme,
                    focused,
                    SELECTED,
                    if HOVER { Pointer::Down } else { Pointer::Away },
                    false,
                    MENU,
                    PINS,
                )
            }),
        }
    }
    if selected {
        class::<true, HOVER, MENU, PINS>()
    } else {
        class::<false, HOVER, MENU, PINS>()
    }
}

/// One source-control command, as tall as the panel's dense rows.
pub(super) fn panel_icon_action<'a>(
    icon_name: Icon,
    label: impl Into<crate::interaction::TipBody<'a>>,
    action: Option<SidebarAction>,
    id: Id,
) -> Element<'a, SidebarAction> {
    crate::ui_controls::icon_button(icon_name, label)
        .dense()
        .on_press_maybe(action)
        .id(id)
        .into()
}

/// A fixed-size icon target whose glyph sits in the middle of its whole
/// hit area, for a row's hover-revealed delete: it spans the row's height
/// and takes the row's style, so it reads as part of the row it ends rather
/// than as a toolbar control laid over it.
///
/// libcosmic's `button::icon` lays its glyph out in a row, and a row has no
/// main-axis alignment: given a fixed width wider than the glyph, the glyph
/// stays at the leading edge and the rest of the target is blank.
pub(super) fn centered_icon_button<'a>(
    icon_name: Icon,
    width: f32,
    height: f32,
) -> button::Button<'a, SidebarAction> {
    button::custom(
        widget::container(widget::icon(icon_name.handle()).size(ROW_ICON_SIZE))
            .class(design::transparent())
            .center(Length::Fill),
    )
    .padding(0)
    .width(width)
    .height(height)
}

/// One icon command in shared workspace chrome.
pub(super) fn icon_action<'a>(
    icon_name: Icon,
    label: impl Into<crate::interaction::TipBody<'a>>,
    action: Option<SidebarAction>,
    id: Id,
) -> Element<'a, SidebarAction> {
    crate::ui_controls::icon_button(icon_name, label)
        .on_press_maybe(action)
        .id(id)
        .into()
}

/// A "new …" command that is a row of its own, on the grid of the rows it
/// creates.
///
/// The rule between the pane and the workspace, doubling as the pane's resize
/// handle.
///
/// A widget of its own rather than `widget::mouse_area`, because `mouse_area`
/// reports pointer motion only while the pointer is inside its own bounds: a
/// handle this narrow would lose the gesture on the first pixel of travel. A
/// widget sees every event, so the grab survives the pointer leaving it.
///
/// Dragging it well inside the narrowest pane folds the pane to its rail,
/// which keeps the handle, so it can be dragged out again. `width` is how
/// wide the pane is while it isn't `compact`.
pub(super) fn resize_handle(
    width: f32,
    compact: bool,
    modal_open: bool,
) -> Splitter<'static, SidebarAction> {
    Splitter::new(
        resize_handle_id(),
        RESIZE_HANDLE_NAME,
        width,
        EXPANDED_WIDTH_MIN,
        EXPANDED_WIDTH_MAX,
        SplitterEdge::Trailing,
        modal_open,
        |width| SidebarAction::Resize { width },
        || SidebarAction::ResizeFinished,
    )
    .default_width(DEFAULT_EXPANDED_WIDTH)
    .closes(
        compact,
        COMPACT_WIDTH,
        (EXPANDED_WIDTH_MIN + COMPACT_WIDTH) / 2.0,
        SidebarAction::SetProjectsCollapsed,
    )
    .quiet()
}

/// A badge's palette. `Warning` and `Danger` are for what needs the user;
/// see [`design::warning_color`]. Durable facts, such as uncommitted changes,
/// are `Neutral`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeTone {
    Neutral,
    Success,
    Warning,
    Danger,
}

pub(super) fn status_summary(
    detached: bool,
    locked: bool,
    dirty: Option<&DirtyState>,
    untracked_omitted: bool,
    ahead: Option<u64>,
    behind: Option<u64>,
) -> String {
    let mut parts = Vec::with_capacity(4);
    match dirty {
        Some(dirty) if dirty.is_dirty() => parts.push(dirty_label(dirty, untracked_omitted)),
        Some(_) if untracked_omitted => parts.push("no tracked changes".to_owned()),
        Some(_) => parts.push("no changes".to_owned()),
        None => parts.push("status unavailable".to_owned()),
    }
    if detached {
        parts.push("detached".to_owned());
    }
    if let Some(ahead) = ahead.filter(|ahead| *ahead > 0) {
        parts.push(format!("{ahead} ahead"));
    }
    if let Some(behind) = behind.filter(|behind| *behind > 0) {
        parts.push(format!("{behind} behind"));
    }
    if locked {
        parts.push("locked".to_owned());
    }
    parts.join(", ")
}

/// `1 change`, `3 tracked changes`: how much a worktree has uncommitted,
/// saying when untracked files were not counted.
pub(super) fn dirty_label(dirty: &DirtyState, untracked_omitted: bool) -> String {
    let count = dirty_count(dirty);
    format!(
        "{count} {}{}",
        if untracked_omitted { "tracked " } else { "" },
        if count == 1 { "change" } else { "changes" }
    )
}

pub(super) fn dirty_count(dirty: &DirtyState) -> u64 {
    u64::from(dirty.staged)
        + u64::from(dirty.unstaged)
        + u64::from(dirty.untracked)
        + u64::from(dirty.conflicted)
        + u64::from(dirty.submodule)
}

pub(super) fn check_tone(status: CheckStatus) -> BadgeTone {
    match status {
        CheckStatus::Passing => BadgeTone::Success,
        CheckStatus::Pending => BadgeTone::Neutral,
        CheckStatus::Failing => BadgeTone::Danger,
        CheckStatus::Unknown => BadgeTone::Neutral,
    }
}

pub(super) fn check_description(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Passing => "passing",
        CheckStatus::Pending => "pending",
        CheckStatus::Failing => "failing",
        CheckStatus::Unknown => "unknown",
    }
}

/// A row icon in one of the semantic tones.
///
/// The tone is resolved by the drawing theme rather than read from the
/// process-global one while the view is built, so a row that carries a tone
/// costs no theme lock per frame.
pub(super) fn toned_icon<'a, Message: 'a>(
    icon_name: Icon,
    tone: BadgeTone,
) -> Element<'a, Message> {
    toned_icon_sized(icon_name, tone, ROW_ICON_SIZE)
}

pub fn toned_icon_sized<'a, Message: 'a>(
    icon_name: Icon,
    tone: BadgeTone,
    size: u16,
) -> Element<'a, Message> {
    widget::container(widget::icon(icon_name.handle()).size(size))
        .class(theme::Container::custom(move |theme| {
            let cosmic = theme.cosmic();
            cosmic::iced::widget::container::Style {
                icon_color: Some(match tone {
                    BadgeTone::Success => cosmic.success.base.into(),
                    BadgeTone::Warning => cosmic.warning.base.into(),
                    BadgeTone::Danger => cosmic.destructive.base.into(),
                    BadgeTone::Neutral => design::muted_icon_color(theme),
                }),
                ..Default::default()
            }
        }))
        .into()
}

/// A badge: a toned glyph that explains itself on hover.
///
/// Public and generic over the message because the context rail draws the very
/// same badges as the navigation rail, and two rails describing one worktree
/// differently is the defect this shares its way out of.
pub fn status_icon<'a, Message: Clone + 'a>(
    icon_name: Icon,
    label: impl Into<Cow<'a, str>> + 'a,
    tone: BadgeTone,
) -> Element<'a, Message> {
    crate::interaction::tooltip(
        toned_icon(icon_name, tone),
        crate::interaction::TipBody::Text(label.into()),
    )
}

pub fn check_indicator<Message: Clone + 'static>(status: CheckStatus) -> Element<'static, Message> {
    if status == CheckStatus::Pending {
        return crate::interaction::tooltip(
            crate::ui_controls::activity_spinner(
                f32::from(ROW_ICON_SIZE),
                design::muted_icon_color,
            ),
            "CI checks pending or running",
        );
    }
    status_icon(
        match status {
            CheckStatus::Passing => Icon::Check,
            CheckStatus::Failing => Icon::Error,
            _ => Icon::Info,
        },
        check_description(status),
        check_tone(status),
    )
}

#[derive(Debug)]
pub(super) struct FilteredProject<'a> {
    pub(super) project: &'a SidebarProject,
    /// The checkouts whose rows are drawn; see
    /// [`NavigationListState::drawn_worktrees`].
    pub(super) worktrees: Vec<&'a SidebarWorktree>,
    pub(super) channels: Vec<&'a SidebarChannel>,
    /// Pane rows: the Attention list's, or every open pane's while the
    /// project's checkouts are hidden.
    pub(super) cards: Vec<&'a SidebarCard>,
    /// The project's bots whose rows are drawn.
    pub(super) bots: Vec<&'a SidebarBot>,
    /// Precomputed search ranks parallel to `channels`, `worktrees`, `cards`
    /// and `bots` when a search query is active; empty otherwise.
    pub(super) channel_ranks: Vec<usize>,
    pub(super) worktree_ranks: Vec<usize>,
    pub(super) card_ranks: Vec<usize>,
    pub(super) bot_ranks: Vec<usize>,
    pub(super) menus: ProjectMenus<'a>,
    pub(super) nav: &'a NavigationListState,
    pub(super) drawn_followed_card: Option<CardId>,
    /// Where the project's name gives way when it does not fit.
    pub(super) name_edge: crate::ui_controls::FadeEdge,
    /// Whether the list has another project to move this one past, in an
    /// order that is the projects' own.
    pub(super) movable: bool,
}

/// Stable O(N) partition placing non-grouped members before grouped ones.
pub(super) fn stable_partition_grouped<T>(
    members: &mut [T],
    project: &SidebarProject,
    row: impl Fn(&T) -> SelectionRow,
) {
    let primary = super::project_list::primary_worktree_id(project);
    stable_partition_slice(members, |entry| {
        !super::project_list::member_is_grouped(primary, row(entry))
    });
}

/// Stable O(N) partition of `slice` so elements where `keep(x)` is true come
/// first, preserving relative order of both halves without requiring `T: Clone`.
fn stable_partition_slice<T>(slice: &mut [T], mut keep: impl FnMut(&T) -> bool) {
    let mut flags = Vec::with_capacity(slice.len());
    let mut kept = 0usize;
    for item in slice.iter() {
        let is_kept = keep(item);
        flags.push(is_kept);
        kept += usize::from(is_kept);
    }
    if kept == 0 || kept == slice.len() {
        return;
    }
    // In-place cycle-following permutation takes O(N) moves and zero T::Clone.
    let mut dest = Vec::with_capacity(slice.len());
    let mut left = 0usize;
    let mut right = kept;
    for is_kept in flags {
        if is_kept {
            dest.push(left);
            left += 1;
        } else {
            dest.push(right);
            right += 1;
        }
    }
    for start in 0..dest.len() {
        while dest[start] != start {
            let target = dest[start];
            slice.swap(start, target);
            dest.swap(start, target);
        }
    }
}

/// Merges pre-sorted `(item, rank)` runs for channels, worktrees, cards and
/// bots in O(N), breaking ties in exact `channels -> worktrees -> cards -> bots`
/// order, so a search for a project goes on to its work first.
pub(super) fn merge_ranked_members<T>(
    channels: impl IntoIterator<Item = (T, usize)>,
    worktrees: impl IntoIterator<Item = (T, usize)>,
    cards: impl IntoIterator<Item = (T, usize)>,
    bots: impl IntoIterator<Item = (T, usize)>,
    project: &SidebarProject,
    nav: &NavigationListState,
    row: impl Fn(&T) -> SelectionRow,
) -> Vec<T> {
    let mut channels = channels.into_iter().peekable();
    let mut worktrees = worktrees.into_iter().peekable();
    let mut cards = cards.into_iter().peekable();
    let mut bots = bots.into_iter().peekable();
    let mut merged = Vec::with_capacity(
        channels.size_hint().0 + worktrees.size_hint().0 + cards.size_hint().0 + bots.size_hint().0,
    );
    loop {
        // The first of the equally good runs is taken.
        let next = [
            channels.peek().map(|(_, rank)| *rank),
            worktrees.peek().map(|(_, rank)| *rank),
            cards.peek().map(|(_, rank)| *rank),
            bots.peek().map(|(_, rank)| *rank),
        ]
        .into_iter()
        .enumerate()
        .filter_map(|(run, rank)| Some((rank?, run)))
        .min();
        let item = match next {
            None => break,
            Some((_, 0)) => channels.next(),
            Some((_, 1)) => worktrees.next(),
            Some((_, 2)) => cards.next(),
            Some(_) => bots.next(),
        };
        merged.extend(item.map(|(item, _)| item));
    }
    if nav.worktree_display(project.id) != crate::settings::SidebarWorktrees::Expanded {
        stable_partition_grouped(&mut merged, project, row);
    }
    merged
}

/// Cache each visible row's rank once. Newly created channels precede the
/// saved mixed order; new worktrees follow it. Neither changes the relative
/// order the user chose for existing destinations.
pub fn apply_navigation_order<T>(
    rows: &mut [T],
    order: &[crate::workspace_model::NavigationItem],
    item: impl Fn(&T) -> crate::workspace_model::NavigationItem,
) {
    apply_partial_navigation_order(rows, order, |row| Some(item(row)));
}

/// [`apply_navigation_order`] for rows some of which name no destination,
/// such as a pane whose checkout is unknown. Those keep their relative order
/// after every row that names one.
pub(super) fn apply_partial_navigation_order<T>(
    rows: &mut [T],
    order: &[crate::workspace_model::NavigationItem],
    item: impl Fn(&T) -> Option<crate::workspace_model::NavigationItem>,
) {
    if order.is_empty() || rows.len() < 2 {
        return;
    }
    let ranks: std::collections::HashMap<_, _> = order
        .iter()
        .enumerate()
        .map(|(rank, item)| (item, rank))
        .collect();
    rows.sort_by_cached_key(|row| {
        let Some(item) = item(row) else {
            return (3, 0);
        };
        match ranks.get(&item) {
            Some(rank) => (1, *rank),
            None if matches!(item, crate::workspace_model::NavigationItem::Channel(_)) => (0, 0),
            None => (2, 0),
        }
    });
}

pub(super) fn navigation_item(
    project: &SidebarProject,
    row: SelectionRow,
) -> Option<crate::workspace_model::NavigationItem> {
    use crate::workspace_model::NavigationItem;
    match row {
        SelectionRow::Channel(id) => Some(NavigationItem::Channel(id)),
        SelectionRow::Worktree(_, id) => project
            .worktrees
            .iter()
            .find(|worktree| worktree.id == id)
            .map(|worktree| NavigationItem::Worktree(worktree.path.clone())),
        // A pane row stands where its checkout does.
        SelectionRow::Card(id) => {
            let worktree = project.panes.iter().find(|card| card.id == id)?.worktree?;
            project
                .worktrees
                .iter()
                .find(|row| row.id == worktree)
                .map(|row| row.path.clone())
                .or_else(|| project.folder_key().map(|key| key.canonical_path))
                .map(NavigationItem::Worktree)
        }
        SelectionRow::Project(_) | SelectionRow::Bot(_) => None,
    }
}

pub(super) fn navigation_search_ranks(
    project: &SidebarProject,
    query: &str,
) -> std::collections::HashMap<SelectionRow, usize> {
    let prepared = crate::search_match::PreparedQuery::new(query);
    project
        .channels
        .iter()
        .map(|channel| {
            (
                SelectionRow::Channel(channel.id),
                prepared.score(&channel.folded_title).unwrap_or(usize::MAX),
            )
        })
        .chain(project.worktrees.iter().map(|worktree| {
            (
                SelectionRow::Worktree(project.id, worktree.id),
                worktree
                    .search_rank_prepared(query, &prepared)
                    .unwrap_or(usize::MAX),
            )
        }))
        .chain(project.panes.iter().map(|card| {
            (
                SelectionRow::Card(card.id),
                card.search_rank_prepared(Some(project), query, &prepared)
                    .unwrap_or(usize::MAX),
            )
        }))
        .collect()
}

/// The rail has room only for rows worth a glance: a search's matches, where
/// the user is, news, what the Attention list holds, live agents, deletions,
/// and rows the Attention list keeps in place. Drawing and keyboard order both
/// ask this, so the two cannot disagree about which rows exist.
pub(super) fn compact_rail_shows_channel(
    nav: &NavigationListState,
    channel: &SidebarChannel,
) -> bool {
    let row = SelectionRow::Channel(channel.id);
    // The Attention list holds only channels worth a glance.
    nav.filter == SidebarFilter::Attention
        || compact_rail_searching(nav)
        || channel.selected
        || channel.deletion.is_some()
        || rail_holds(
            nav,
            row,
            channel.needs_attention()
                || channel.unread
                || channel.activity.is_some()
                || nav.retained_in_attention(row),
            channel.attention.waits_on_user()
                || channel
                    .activity
                    .is_some_and(crate::agent::ActivityState::waits_on_user),
        )
}

/// [`compact_rail_shows_channel`], for a bot under its project.
pub(super) fn compact_rail_shows_bot(nav: &NavigationListState, bot: &SidebarBot) -> bool {
    nav.filter == SidebarFilter::Attention
        || compact_rail_searching(nav)
        || bot.selected
        || rail_holds(
            nav,
            SelectionRow::Bot(bot.id),
            bots::worth_a_glance(bot),
            bot.asks(),
        )
}

/// Whether the rail draws `row`, which `news` says is worth a glance now.
/// While the pointer holds the rail, a row it drew stays drawn though what
/// put it there is over, and a row whose agent `asks` the user for something
/// joins at once. Other news waits for the pointer to leave: the rail keeps
/// its rows in list order, so a row joining above the one under the pointer
/// would push that one down (#4770).
pub(super) fn rail_holds(
    nav: &NavigationListState,
    row: SelectionRow,
    news: bool,
    asks: bool,
) -> bool {
    match nav.list_hold.get() {
        Some(hold) if !compact_rail_searching(nav) => hold.rail.contains(&row) || (news && asks),
        _ => news,
    }
}

/// [`compact_rail_shows_channel`], for a worktree. A worktree with open panes
/// counts as where the user is: the rail is how they switch back to it.
pub(super) fn compact_rail_shows_worktree(
    nav: &NavigationListState,
    project: ProjectId,
    worktree: &SidebarWorktree,
) -> bool {
    let activity = nav.agent_activity(project, worktree.id);
    compact_rail_searching(nav)
        || nav.drawn_selection()
            == Some(SidebarSelection::Worktree {
                project_id: project,
                worktree_id: worktree.id,
            })
        || nav.worktree_has_panes(project, worktree.id)
        || worktree.deletion.is_some()
        || rail_holds(
            nav,
            SelectionRow::Worktree(project, worktree.id),
            nav.worktree_attention(project, worktree.id)
                .state()
                .is_some(),
            activity.is_some_and(crate::agent::ActivityState::waits_on_user),
        )
}

/// The rail searches only while its popover holds the query.
pub(super) fn compact_rail_searching(nav: &NavigationListState) -> bool {
    nav.controls_expanded && !nav.query.trim().is_empty()
}

/// The selectable rows actually drawn, including disclosure and filter state.
pub fn visible_selection_rows(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
) -> Vec<SelectionRow> {
    let nav = &state.nav;
    let searching = (!compact || nav.controls_expanded) && !nav.query.trim().is_empty();
    let mut rows = Vec::new();
    for project in filtered_projects(
        &model.projects,
        model.project_menus(),
        nav,
        state.drawn_followed_card(),
        compact,
    ) {
        rows.push(SelectionRow::Project(project.project.id));
        // One that stands in for its contents has its bots' rows all the same,
        // and nothing to fold.
        if searching
            || project.project.stand_in().is_some()
            || !nav.collapsed_projects.contains(&project.project.id)
        {
            let bots = project
                .bots
                .iter()
                .filter(|bot| !compact || compact_rail_shows_bot(nav, bot))
                .map(|bot| SelectionRow::Bot(bot.id));
            if searching {
                let merged = merge_ranked_members(
                    project
                        .channels
                        .iter()
                        .zip(&project.channel_ranks)
                        .filter(|(channel, _)| channel.deletion != Some(RowDeletion::Deleting))
                        .filter(|(channel, _)| !compact || compact_rail_shows_channel(nav, channel))
                        .map(|(channel, &rank)| (SelectionRow::Channel(channel.id), rank)),
                    project
                        .worktrees
                        .iter()
                        .zip(&project.worktree_ranks)
                        .filter(|(worktree, _)| worktree.deletion != Some(RowDeletion::Deleting))
                        .filter(|(worktree, _)| {
                            !compact
                                || compact_rail_shows_worktree(nav, project.project.id, worktree)
                        })
                        .map(|(worktree, &rank)| {
                            (
                                SelectionRow::Worktree(project.project.id, worktree.id),
                                rank,
                            )
                        }),
                    project
                        .cards
                        .iter()
                        .zip(&project.card_ranks)
                        .map(|(card, &rank)| (SelectionRow::Card(card.id), rank)),
                    bots.zip(project.bot_ranks.iter().copied()),
                    project.project,
                    nav,
                    |row| *row,
                );
                rows.extend(merged);
            } else {
                rows.extend(bots);
                let first = rows.len();
                rows.extend(
                    project
                        .channels
                        .iter()
                        .filter(|channel| channel.deletion != Some(RowDeletion::Deleting))
                        .filter(|channel| !compact || compact_rail_shows_channel(nav, channel))
                        .map(|channel| SelectionRow::Channel(channel.id)),
                );
                rows.extend(
                    project
                        .worktrees
                        .iter()
                        .filter(|worktree| worktree.deletion != Some(RowDeletion::Deleting))
                        .filter(|worktree| {
                            !compact
                                || compact_rail_shows_worktree(nav, project.project.id, worktree)
                        })
                        .map(|worktree| SelectionRow::Worktree(project.project.id, worktree.id)),
                );
                rows.extend(project.cards.iter().map(|card| SelectionRow::Card(card.id)));
                ordered_members(&mut rows[first..], project.project, nav, compact, |row| {
                    *row
                });
            }
        }
    }
    rows.extend(
        other_folder_rows(&model.other_folders, nav, compact)
            .into_iter()
            .map(|card| SelectionRow::Card(card.id)),
    );
    if nav.in_progress_open {
        rows.extend(
            in_progress_rows(&model.projects, &model.other_folders, nav, compact)
                .into_iter()
                .map(InProgressRow::row),
        );
    }
    rows
}

/// A compact query applies only while its search popover is available.
/// Closing the controls clears the query anyway; this keeps a query restored
/// from an older saved view from filtering the rail invisibly.
pub(super) fn project_filter_query(nav: &NavigationListState, compact: bool) -> Box<str> {
    if compact && !nav.controls_expanded {
        fold("")
    } else {
        fold(nav.query.trim())
    }
}

/// The panes outside every listed project that the list names after the
/// projects: every one, or in the Attention list those it keeps in its main
/// section. No checkout's row could stand for one, so showing checkouts hides
/// none.
pub(super) fn other_folder_rows<'a>(
    cards: &'a [SidebarCard],
    nav: &NavigationListState,
    compact: bool,
) -> Vec<&'a SidebarCard> {
    let query = project_filter_query(nav, compact);
    let prepared = (!query.is_empty()).then(|| crate::search_match::PreparedQuery::new(&query));
    cards
        .iter()
        .filter(|card| nav.filter == SidebarFilter::All || nav.lists_card(card))
        .filter(|card| {
            prepared
                .as_ref()
                .is_none_or(|prepared| card.search_rank_prepared(None, &query, prepared).is_some())
        })
        .collect()
}

pub(super) fn filtered_projects<'a>(
    projects: &'a [SidebarProject],
    menus: ProjectMenus<'a>,
    nav: &'a NavigationListState,
    drawn_followed_card: Option<CardId>,
    compact: bool,
) -> Vec<FilteredProject<'a>> {
    let query = project_filter_query(nav, compact);
    let prepared = (!query.is_empty()).then(|| crate::search_match::PreparedQuery::new(&query));
    let menus = ProjectMenus {
        selected_undeletable: nav.selected_undeletable(projects),
        ..menus
    };
    let mut filtered: Vec<(usize, FilteredProject<'a>)> = projects
        .iter()
        .enumerate()
        .filter_map(|(index, project)| {
            let menus = ProjectMenus {
                between: (index > 0, index + 1 < projects.len()),
                arranged: !project.navigation_order.is_empty(),
                ..menus.of(project)
            };
            let project_rank = prepared
                .as_ref()
                .and_then(|prepared| project.search_rank_prepared(&query, prepared));
            let project_matches = prepared.is_none() || project_rank.is_some();
            // Each request is a row of the project's own, found by its name.
            let mut best_request_rank = usize::MAX;
            let mut offers_request = false;
            for request in nav.project_requests(project.id) {
                if let Some(prepared) = &prepared {
                    if let Some(rank) = prepared.score(&fold(&request.name)) {
                        best_request_rank = best_request_rank.min(rank);
                        offers_request = true;
                    } else if project_matches {
                        offers_request = true;
                    }
                } else {
                    offers_request = true;
                    break;
                }
            }
            let (bots, bot_ranks) =
                filtered_bots(nav, project.id, prepared.as_ref(), project_matches);
            // A project that stands in for its contents (see
            // `SidebarProject::stand_in`) draws none of its children, so it must
            // not be matched or counted through them either: the attention
            // filter asks which worktrees need looking at, and
            // rows from a read that has since failed cannot answer that. The
            // project itself survives every filter, because a project that
            // cannot be read is exactly something needing attention, and
            // hiding it is the complaint this row exists to answer. Its bots
            // are the daemon's and known without it, as its requests are.
            if project.stand_in().is_some() {
                let best_rank = project_rank
                    .unwrap_or(usize::MAX)
                    .min(best_request_rank)
                    .min(bot_ranks.first().copied().unwrap_or(usize::MAX));
                return (project_matches
                    || offers_request
                    || !bots.is_empty()
                    || !project.operations.is_empty())
                .then_some((
                    best_rank,
                    FilteredProject {
                        project,
                        worktrees: Vec::new(),
                        channels: Vec::new(),
                        cards: Vec::new(),
                        bots,
                        channel_ranks: Vec::new(),
                        worktree_ranks: Vec::new(),
                        card_ranks: Vec::new(),
                        bot_ranks,
                        menus,
                        nav,
                        drawn_followed_card,
                        name_edge: Default::default(),
                        movable: false,
                    },
                ));
            }
            let (channels, channel_ranks) = if let Some(prepared) = &prepared {
                let mut pairs: Vec<(&'a SidebarChannel, usize)> =
                    channels_in_display_order(project.channels.iter().filter(|channel| {
                        match nav.filter {
                            SidebarFilter::All => true,
                            SidebarFilter::Attention => nav.lists_channel(channel),
                        }
                    }))
                    .into_iter()
                    .filter_map(|channel| {
                        let rank = prepared.score(&channel.folded_title);
                        if project_matches || rank.is_some() {
                            Some((channel, rank.unwrap_or(usize::MAX)))
                        } else {
                            None
                        }
                    })
                    .collect();
                pairs.sort_by_key(|(_, rank)| *rank);
                pairs.into_iter().unzip()
            } else {
                let channels =
                    channels_in_display_order(project.channels.iter().filter(|channel| {
                        match nav.filter {
                            SidebarFilter::All => true,
                            SidebarFilter::Attention => nav.lists_channel(channel),
                        }
                    }));
                (channels, Vec::new())
            };
            // The Attention list names the panes needing the user instead of
            // their checkouts; hidden checkouts give way to every open pane.
            let lists_panes = nav.lists_panes(project);
            let (cards, card_ranks) = if nav.filter == SidebarFilter::Attention || lists_panes {
                if let Some(prepared) = &prepared {
                    let mut pairs: Vec<(&'a SidebarCard, usize)> = cards_in_display_order(
                        project,
                        nav.worktree_sort,
                        project
                            .panes
                            .iter()
                            .filter(|card| lists_panes || nav.lists_card(card)),
                    )
                    .into_iter()
                    .filter_map(|card| {
                        let rank = card.search_rank_prepared(Some(project), &query, prepared);
                        if project_matches || rank.is_some() {
                            Some((card, rank.unwrap_or(usize::MAX)))
                        } else {
                            None
                        }
                    })
                    .collect();
                    pairs.sort_by_key(|(_, rank)| *rank);
                    pairs.into_iter().unzip()
                } else {
                    let cards = cards_in_display_order(
                        project,
                        nav.worktree_sort,
                        project
                            .panes
                            .iter()
                            .filter(|card| lists_panes || nav.lists_card(card)),
                    );
                    (cards, Vec::new())
                }
            } else {
                (Vec::new(), Vec::new())
            };
            let (worktrees, worktree_ranks) = if let Some(prepared) = &prepared {
                nav.drawn_worktrees_ranked_sorted(project, &query, prepared, project_matches)
            } else {
                let worktrees = nav.drawn_unfiltered_worktrees_in_display_order(project);
                (worktrees, Vec::new())
            };
            let visible = match nav.filter {
                SidebarFilter::All => {
                    project_matches
                        || offers_request
                        || !worktrees.is_empty()
                        || !channels.is_empty()
                        || !cards.is_empty()
                        || !bots.is_empty()
                }
                // One that cannot be read needs attention itself, whatever
                // its rows do.
                SidebarFilter::Attention => {
                    !channels.is_empty()
                        || !cards.is_empty()
                        || !bots.is_empty()
                        || offers_request
                        || (project_matches && project.read_failure().is_some())
                }
            };
            let best_rank = project_rank
                .unwrap_or(usize::MAX)
                .min(best_request_rank)
                .min(channel_ranks.first().copied().unwrap_or(usize::MAX))
                .min(worktree_ranks.first().copied().unwrap_or(usize::MAX))
                .min(card_ranks.first().copied().unwrap_or(usize::MAX))
                .min(bot_ranks.first().copied().unwrap_or(usize::MAX));
            (visible || !project.operations.is_empty()).then_some((
                best_rank,
                FilteredProject {
                    project,
                    worktrees,
                    channels,
                    cards,
                    bots,
                    channel_ranks,
                    worktree_ranks,
                    card_ranks,
                    bot_ranks,
                    menus,
                    nav,
                    drawn_followed_card,
                    name_edge: Default::default(),
                    movable: false,
                },
            ))
        })
        .collect();
    if prepared.is_some() {
        filtered.sort_by_key(|(rank, _)| *rank);
    }
    filtered.into_iter().map(|(_, project)| project).collect()
}

/// The bots of `project` whose rows are drawn, and while a search is active how
/// well it finds each, best first. One found by what else its row tells ranks
/// with those listed for their project.
fn filtered_bots<'a>(
    nav: &'a NavigationListState,
    project: ProjectId,
    prepared: Option<&crate::search_match::PreparedQuery>,
    project_matches: bool,
) -> (Vec<&'a SidebarBot>, Vec<usize>) {
    let listed = nav
        .project_bots(project)
        .iter()
        .filter(|bot| nav.filter == SidebarFilter::All || nav.lists_bot(bot));
    let Some(prepared) = prepared else {
        return (listed.collect(), Vec::new());
    };
    let query = crate::bot::Query::new(&nav.query);
    let mut found: Vec<_> = listed
        .filter_map(|bot| {
            let rank = prepared.score(&fold(&bot.name));
            (project_matches || rank.is_some() || bots::bot_matches(bot, &query))
                .then_some((bot, rank.unwrap_or(usize::MAX)))
        })
        .collect();
    found.sort_by_key(|(_, rank)| *rank);
    found.into_iter().unzip()
}

/// Maximum number of cached project worktree display orders / search prefixes
/// kept per thread.
const WORKTREE_CACHE_CAPACITY: usize = 64;

#[cfg(test)]
thread_local! {
    /// How many times `cached_worktree_display_order` sorted a project's
    /// worktrees from scratch.
    static WORKTREE_DISPLAY_ORDER_SORTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many individual `SidebarWorktree::search_rank_prepared` evaluations
    /// ran inside `rank_worktrees_in_display_order`.
    static WORKTREE_SEARCH_SCORES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct CachedWorktreeOrder {
    worktrees_revision: u64,
    sort: crate::settings::WorktreeSort,
    primary_path: PathBuf,
    /// Worktree indices `0..project.worktrees.len()` sorted in exact display
    /// order (primary first, then `compare_worktree_display_order`, stable on
    /// ties).
    ordered: Arc<[u32]>,
}

struct WorktreeSearchCacheEntry {
    project_id: ProjectId,
    worktrees_revision: u64,
    sort: crate::settings::WorktreeSort,
    primary_path: PathBuf,
    query: String,
    /// `(display_pos, search_rank)` sorted by `display_pos` ascending for every
    /// worktree where `search_rank_prepared` returned `Some(rank)`.
    matched: Vec<(u32, usize)>,
}

thread_local! {
    static WORKTREE_ORDER_CACHE: std::cell::RefCell<Vec<CachedWorktreeOrder>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static WORKTREE_SEARCH_CACHE: std::cell::RefCell<Vec<WorktreeSearchCacheEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn cached_worktree_display_order(
    project: &SidebarProject,
    sort: crate::settings::WorktreeSort,
) -> Arc<[u32]> {
    let revision = SharedRevisioned::revision(&project.worktrees);
    let primary_path = project.primary_worktree();
    WORKTREE_ORDER_CACHE.with(|cache| {
        let mut entries = cache.borrow_mut();
        if let Some(pos) = entries.iter().position(|entry| {
            entry.worktrees_revision == revision
                && entry.sort == sort
                && entry.primary_path.as_path() == primary_path
        }) {
            if pos > 0 {
                let entry = entries.remove(pos);
                entries.insert(0, entry);
            }
            return Arc::clone(&entries[0].ordered);
        }
        #[cfg(test)]
        WORKTREE_DISPLAY_ORDER_SORTS.with(|count| count.set(count.get() + 1));
        let len = project.worktrees.len();
        assert!(len <= u32::MAX as usize, "worktree count exceeds u32");
        let primary = project.primary_row().map(|row| project.worktrees[row].id);
        let mut indices: Vec<u32> = (0..len).map(|index| index as u32).collect();
        indices.sort_by(|&left_idx, &right_idx| {
            let left = &project.worktrees[left_idx as usize];
            let right = &project.worktrees[right_idx as usize];
            let left_primary = Some(left.id) == primary;
            let right_primary = Some(right.id) == primary;
            right_primary
                .cmp(&left_primary)
                .then_with(|| compare_worktree_display_order(sort, left, right))
        });
        let ordered: Arc<[u32]> = Arc::from(indices);
        if entries.len() >= WORKTREE_CACHE_CAPACITY {
            entries.pop();
        }
        entries.insert(
            0,
            CachedWorktreeOrder {
                worktrees_revision: revision,
                sort,
                primary_path: primary_path.to_path_buf(),
                ordered: Arc::clone(&ordered),
            },
        );
        ordered
    })
}

/// All worktrees of `project` in exact display order, reusing the per-revision
/// precomputed `u32` permutation so repeated frames avoid `O(W log W)` string
/// and path comparisons.
pub(super) fn all_worktrees_in_display_order(
    project: &SidebarProject,
    sort: crate::settings::WorktreeSort,
) -> Vec<&SidebarWorktree> {
    if project.worktrees.is_empty() {
        return Vec::new();
    }
    let ordered = cached_worktree_display_order(project, sort);
    ordered
        .iter()
        .map(|&index| &project.worktrees[index as usize])
        .collect()
}

/// Whether `new_query`'s matching worktrees are guaranteed to be a subset of
/// `prev_query`'s matching worktrees under [`SidebarWorktree::search_rank_prepared`].
///
/// `PreparedQuery::score` is a subsequence check (monotonic under prefix
/// extension), and the `folded_path.find` fallback only activates when
/// `query.contains('/')`, so introducing `'/'` for the first time can match
/// worktrees that were previously unmatched and must trigger a full scan.
fn worktree_query_narrows(prev_query: &str, new_query: &str) -> bool {
    !prev_query.is_empty()
        && new_query.starts_with(prev_query)
        && (prev_query.contains('/') || !new_query.contains('/'))
}

/// Filters and ranks `project.worktrees` for `query`, ordering by
/// `(search_rank, display_pos)` using a cached `u32` display order and prefix
/// search narrowing. Matches `drawn_worktrees_ranked` + `sort_ranked_worktrees`
/// identically.
pub(super) fn rank_worktrees_in_display_order<'a>(
    project: &'a SidebarProject,
    sort: crate::settings::WorktreeSort,
    query: &str,
    prepared: &crate::search_match::PreparedQuery<'_>,
    selected: Option<WorktreeId>,
    project_matches: bool,
) -> (Vec<&'a SidebarWorktree>, Vec<usize>) {
    if project.worktrees.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let ordered = cached_worktree_display_order(project, sort);
    let revision = SharedRevisioned::revision(&project.worktrees);
    let primary_path = project.primary_worktree();

    // Reuse cached exact matches or narrow from a strictly monotonic prefix.
    let matched: Vec<(u32, usize)> = WORKTREE_SEARCH_CACHE.with(|cache| {
        let mut entries = cache.borrow_mut();
        let cached_pos = entries.iter().position(|entry| {
            entry.project_id == project.id
                && entry.worktrees_revision == revision
                && entry.sort == sort
                && entry.primary_path.as_path() == primary_path
        });
        if let Some(pos) = cached_pos {
            if pos > 0 {
                let entry = entries.remove(pos);
                entries.insert(0, entry);
            }
            let entry = &mut entries[0];
            if entry.query == query {
                return entry.matched.clone();
            }
            if worktree_query_narrows(&entry.query, query) {
                let mut narrowed = Vec::with_capacity(entry.matched.len());
                for &(display_pos, _) in &entry.matched {
                    #[cfg(test)]
                    WORKTREE_SEARCH_SCORES.with(|count| count.set(count.get() + 1));
                    let worktree = &project.worktrees[ordered[display_pos as usize] as usize];
                    if let Some(rank) = worktree.search_rank_prepared(query, prepared) {
                        narrowed.push((display_pos, rank));
                    }
                }
                entry.query.clear();
                entry.query.push_str(query);
                entry.matched.clone_from(&narrowed);
                return narrowed;
            }
        }
        let mut full = Vec::new();
        for (display_pos, &wt_idx) in ordered.iter().enumerate() {
            #[cfg(test)]
            WORKTREE_SEARCH_SCORES.with(|count| count.set(count.get() + 1));
            let worktree = &project.worktrees[wt_idx as usize];
            if let Some(rank) = worktree.search_rank_prepared(query, prepared) {
                full.push((display_pos as u32, rank));
            }
        }
        if let Some(pos) = entries
            .iter()
            .position(|entry| entry.project_id == project.id)
        {
            entries.remove(pos);
        } else if entries.len() >= WORKTREE_CACHE_CAPACITY {
            entries.pop();
        }
        entries.insert(
            0,
            WorktreeSearchCacheEntry {
                project_id: project.id,
                worktrees_revision: revision,
                sort,
                primary_path: primary_path.to_path_buf(),
                query: query.to_owned(),
                matched: full.clone(),
            },
        );
        full
    });

    if project_matches {
        let mut ranked_matches: Vec<(usize, u32)> = matched
            .iter()
            .map(|&(display_pos, rank)| (rank, display_pos))
            .collect();
        ranked_matches.sort_unstable();
        let mut worktrees = Vec::with_capacity(ordered.len());
        let mut ranks = Vec::with_capacity(ordered.len());
        for (rank, display_pos) in ranked_matches {
            worktrees.push(&project.worktrees[ordered[display_pos as usize] as usize]);
            ranks.push(rank);
        }
        // `matched` is sorted by `display_pos` ascending, so a single linear
        // pass appends all non-matching worktrees in exact display order.
        let mut match_cursor = 0usize;
        for (display_pos, &wt_idx) in ordered.iter().enumerate() {
            if let Some(&(matched_pos, _)) = matched.get(match_cursor)
                && matched_pos as usize == display_pos
            {
                match_cursor += 1;
                continue;
            }
            worktrees.push(&project.worktrees[wt_idx as usize]);
            ranks.push(usize::MAX);
        }
        return (worktrees, ranks);
    }

    let mut keyed: Vec<(usize, u32)> = matched
        .iter()
        .map(|&(display_pos, rank)| (rank, display_pos))
        .collect();
    if let Some(selected_id) = selected {
        let already_included = matched.iter().any(|&(display_pos, _)| {
            project.worktrees[ordered[display_pos as usize] as usize].id == selected_id
        });
        if !already_included
            && let Some(display_pos) = ordered
                .iter()
                .position(|&wt_idx| project.worktrees[wt_idx as usize].id == selected_id)
        {
            keyed.push((usize::MAX, display_pos as u32));
        }
    }
    keyed.sort_unstable();
    let mut worktrees = Vec::with_capacity(keyed.len());
    let mut ranks = Vec::with_capacity(keyed.len());
    for (rank, display_pos) in keyed {
        worktrees.push(&project.worktrees[ordered[display_pos as usize] as usize]);
        ranks.push(rank);
    }
    (worktrees, ranks)
}

/// Orders worktrees with precomputed search ranks in a single pass: search rank
/// first, then primary worktree first, then the user's worktree sort order,
/// then path. Matches `worktrees_in_display_order` followed by a stable sort
/// by rank.
#[cfg(test)]
fn sort_ranked_worktrees<'a>(
    project: &SidebarProject,
    sort: crate::settings::WorktreeSort,
    rows: Vec<(&'a SidebarWorktree, usize)>,
) -> (Vec<&'a SidebarWorktree>, Vec<usize>) {
    let primary = project.primary_row().map(|row| project.worktrees[row].id);
    let mut keyed: Vec<(usize, bool, &'a SidebarWorktree)> = rows
        .into_iter()
        .map(|(worktree, rank)| (rank, Some(worktree.id) == primary, worktree))
        .collect();
    keyed.sort_by(|(lr, lp, left), (rr, rp, right)| {
        lr.cmp(rr)
            .then_with(|| rp.cmp(lp))
            .then_with(|| compare_worktree_display_order(sort, left, right))
    });
    let mut worktrees = Vec::with_capacity(keyed.len());
    let mut ranks = Vec::with_capacity(keyed.len());
    for (rank, _, worktree) in keyed {
        worktrees.push(worktree);
        ranks.push(rank);
    }
    (worktrees, ranks)
}

fn compare_worktree_display_order(
    sort: crate::settings::WorktreeSort,
    left: &SidebarWorktree,
    right: &SidebarWorktree,
) -> std::cmp::Ordering {
    use crate::settings::WorktreeSort;
    match sort {
        WorktreeSort::Alphabetical => left.chrome.label.cmp(&right.chrome.label),
        order => match (left.created_at_unix_ms, right.created_at_unix_ms) {
            (Some(left), Some(right)) => {
                if order == WorktreeSort::Newest {
                    right.cmp(&left)
                } else {
                    left.cmp(&right)
                }
            }
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        },
    }
    .then_with(|| left.path.cmp(&right.path))
}

/// The one place a project's worktree rows are ordered for display.
///
/// The primary worktree is pinned first whatever order is asked for: it is the
/// repository itself rather than one of its branches and it is never the
/// newest, so letting the order move it would hide the row every other row is
/// read relative to.
///
/// A row with no creation time sorts after every row that has one, under both
/// time orders. Creation time is the only evidence a time order can use, and
/// the creation path stamps the instant it created a worktree, so a row
/// without one is a worktree Git listed on a filesystem that keeps no birth
/// time - an import this cannot place in time at all. Sorting those last
/// leaves them out of an answer they cannot contribute to; sorting them first
/// would lift every row of such a filesystem above the worktree the user just
/// made, which is the complaint this ordering exists to answer. Among
/// themselves they fall back to path, which is the same across frames,
/// reloads and restarts.
pub fn worktrees_in_display_order<'a>(
    project: &SidebarProject,
    sort: crate::settings::WorktreeSort,
    rows: impl IntoIterator<Item = &'a SidebarWorktree>,
) -> Vec<&'a SidebarWorktree> {
    // Resolve the primary worktree once instead of comparing paths on every
    // row and every sort step.
    let primary = project.primary_row().map(|row| project.worktrees[row].id);
    let mut keyed = rows
        .into_iter()
        .map(|worktree| (Some(worktree.id) == primary, worktree))
        .collect::<Vec<_>>();
    keyed.sort_by(|(left_primary, left), (right_primary, right)| {
        right_primary
            .cmp(left_primary)
            .then_with(|| compare_worktree_display_order(sort, left, right))
    });
    keyed.into_iter().map(|(_, worktree)| worktree).collect()
}

/// The one place a project's channel rows are ordered for display.
///
/// Newest first, by the creation rank the shared registry assigned. A channel
/// is created to be used now, so it belongs where the pointer already is; and
/// the rank is the registry's, so two windows showing one project show it in
/// one order whichever of them created which channel.
///
/// A channel created here holds a provisional rank one above the highest this
/// window knows until the registry answers, so a channel created a moment ago
/// sorts where its real rank will put it. Equal assigned ranks keep their
/// source order. At the pending sentinel, the later insertion is newer until
/// an authoritative read supplies distinct ranks.
pub fn channels_in_display_order<'a>(
    rows: impl IntoIterator<Item = &'a SidebarChannel>,
) -> Vec<&'a SidebarChannel> {
    // A folded remote create can still carry the pending sentinel. Its stable
    // insertion position is the only creation order known until the read.
    let mut rows = rows.into_iter().collect::<Vec<_>>();
    rows.sort_by_key(|channel| std::cmp::Reverse(channel.ordinal));
    let pending = rows
        .iter()
        .take_while(|channel| channel.ordinal == crate::workspace_model::PENDING_ORDINAL)
        .count();
    rows[..pending].reverse();
    rows
}

/// Pane rows in the order their checkouts are drawn: the primary worktree
/// first, then the worktree order the user chose. Panes in one checkout keep
/// their workspace order, and a pane whose checkout is unknown comes last.
pub(super) fn cards_in_display_order<'a>(
    project: &'a SidebarProject,
    sort: crate::settings::WorktreeSort,
    cards: impl IntoIterator<Item = &'a SidebarCard>,
) -> Vec<&'a SidebarCard> {
    let mut cards = cards.into_iter().collect::<Vec<_>>();
    if cards.len() > 1 {
        // Their own checkouts alone are put in order: a project can have
        // thousands, and this runs with every rebuild of the list.
        let holding: std::collections::HashSet<_> =
            cards.iter().filter_map(|card| card.worktree).collect();
        let positions: std::collections::HashMap<_, _> = worktrees_in_display_order(
            project,
            sort,
            project
                .worktrees
                .iter()
                .filter(|worktree| holding.contains(&worktree.id)),
        )
        .into_iter()
        .enumerate()
        .map(|(position, worktree)| (worktree.id, position))
        .collect();
        // A pane with no checkout row to follow - a Folder project's root, or a
        // conversation split across checkouts - comes after those that have.
        cards.sort_by_key(|card| {
            card.worktree
                .and_then(|id| positions.get(&id).copied())
                .unwrap_or(usize::MAX)
        });
    }
    cards
}

/// The bots and channels of `project` and its open panes outside every channel, in the
/// order the list would show them with nothing folded, filtered or searched.
/// A pane without a row of its own stands where its checkout's row does.
pub fn rows_in_sidebar_order(project: &SidebarProject, state: &SidebarState) -> Vec<SelectionRow> {
    let nav = &state.nav;
    let mut rows: Vec<_> = channels_in_display_order(&project.channels)
        .into_iter()
        .map(|channel| SelectionRow::Channel(channel.id))
        .chain(
            cards_in_display_order(project, nav.worktree_sort, &project.panes)
                .into_iter()
                .map(|card| SelectionRow::Card(card.id)),
        )
        .collect();
    apply_partial_navigation_order(&mut rows, &project.navigation_order, |row| {
        navigation_item(project, *row)
    });
    if nav.filter == SidebarFilter::All
        && nav.worktree_display(project.id) == crate::settings::SidebarWorktrees::Grouped
    {
        // The other checkouts are together at the end.
        let primary = primary_worktree_id(project);
        let grouped: std::collections::HashSet<_> = project
            .panes
            .iter()
            .filter(|card| card.worktree.is_some() && card.worktree != primary)
            .map(|card| SelectionRow::Card(card.id))
            .collect();
        rows.sort_by_key(|row| grouped.contains(row));
    }
    let bots = nav.project_bots(project.id);
    bots.iter()
        .map(|bot| SelectionRow::Bot(bot.id))
        .chain(rows)
        .collect()
}

/// Which rows the list showed, and where, when the pointer came over it.
///
/// Agents start, finish and come to need the user all the time, and each
/// change moved rows between the Attention list's sections, or in and out of
/// the compact rail, under a resting pointer. While the pointer stays, each
/// row stays where it was and shows its new state: a row kept in the main
/// list stays there, a Working row keeps its slot even once its agent
/// finishes or asks something, and a rail row stays drawn. Work that starts
/// meanwhile joins Working after the held rows. Anything else waits for
/// the pointer to leave; the header's attention control still counts it.
/// The one exception is a row whose agent asks the user for something, an
/// approval, plan, question or wait: it joins at once, even above a held
/// row, since hiding a request costs more than a row moving (#4770).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ListHold {
    /// The rows the Attention list's main section listed.
    pub(super) listed: BTreeSet<SelectionRow>,
    /// The Working section's rows, in order.
    pub(super) in_progress: crate::interaction::hover_hold::Held<SelectionRow>,
    /// The rows under the projects that the compact rail drew.
    pub(super) rail: BTreeSet<SelectionRow>,
    /// Whether the list closed with its "Hide handled" control.
    pub(super) hide_read: bool,
}

impl ListHold {
    /// What `state`, holding nothing, shows of `model` now.
    pub(super) fn capture(model: &SidebarModel, state: &SidebarState, compact: bool) -> Self {
        let nav = &state.nav;
        let projects = filtered_projects(
            &model.projects,
            model.project_menus(),
            nav,
            state.drawn_followed_card(),
            compact,
        );
        let other_folders = other_folder_rows(&model.other_folders, nav, compact);
        let mut hold = Self {
            in_progress: crate::interaction::hover_hold::Held::new(
                state
                    .held_progress_rows(model, compact)
                    .map(InProgressRow::row),
            ),
            hide_read: lists_kept_attention_rows(&projects, &other_folders, nav),
            ..Self::default()
        };
        hold.listed.extend(
            other_folders
                .into_iter()
                .filter(|card| nav.lists_card(card))
                .map(|card| SelectionRow::Card(card.id)),
        );
        if compact {
            hold.rail = Self::rail_rows(&model.projects, nav).collect();
        }
        for project in projects {
            hold.listed.extend(
                project
                    .channels
                    .iter()
                    .filter(|channel| nav.lists_channel(channel))
                    .map(|channel| SelectionRow::Channel(channel.id)),
            );
            hold.listed.extend(
                project
                    .cards
                    .iter()
                    .filter(|card| nav.lists_card(card))
                    .map(|card| SelectionRow::Card(card.id)),
            );
            hold.listed.extend(
                project
                    .bots
                    .iter()
                    .filter(|bot| nav.lists_bot(bot))
                    .map(|bot| SelectionRow::Bot(bot.id)),
            );
        }
        hold
    }

    /// The channel, worktree and bot rows the compact rail draws now.
    pub(super) fn rail_rows<'a>(
        projects: &'a [SidebarProject],
        nav: &'a NavigationListState,
    ) -> impl Iterator<Item = SelectionRow> + 'a {
        projects
            .iter()
            .filter(|project| project.stand_in().is_none())
            .flat_map(move |project| {
                let channels = project
                    .channels
                    .iter()
                    .filter(move |channel| compact_rail_shows_channel(nav, channel))
                    .map(|channel| SelectionRow::Channel(channel.id));
                let worktrees = project
                    .worktrees
                    .iter()
                    .filter(move |worktree| compact_rail_shows_worktree(nav, project.id, worktree))
                    .map(move |worktree| SelectionRow::Worktree(project.id, worktree.id));
                channels.chain(worktrees)
            })
            .chain(
                nav.project_bots
                    .values()
                    .flatten()
                    .filter(move |bot| compact_rail_shows_bot(nav, bot))
                    .map(|bot| SelectionRow::Bot(bot.id)),
            )
    }
}

/// One row of the Attention list's "Working" section: a channel or a
/// pane whose agents are working and that needs nothing from the user.
#[derive(Debug, Clone, Copy)]
pub(super) struct InProgressRow<'a> {
    /// The project the row is in; `None` for a pane outside every listed one.
    pub(super) project: Option<&'a SidebarProject>,
    pub(super) item: InProgressItem<'a>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum InProgressItem<'a> {
    Channel(&'a SidebarChannel),
    Card(&'a SidebarCard),
}

impl<'a> InProgressRow<'a> {
    /// Where a pane runs in its project, or else its folder, as its row says
    /// after its title under the project's name.
    pub(super) fn within(self) -> Option<&'a str> {
        match self.item {
            InProgressItem::Card(card) => card.place(self.project),
            InProgressItem::Channel(_) => None,
        }
    }

    /// Where the row is, as its tooltip and accessible name say: the project,
    /// and for a pane the checkout or the folder it runs in.
    pub(super) fn place(self) -> String {
        match (self.project, self.within()) {
            (Some(project), Some(within)) => format!("{} › {within}", project.name),
            (Some(project), None) => project.name.clone(),
            (None, within) => within.unwrap_or(OTHER_FOLDERS).to_owned(),
        }
    }

    pub(super) fn attention(self) -> AttentionSummary {
        match self.item {
            InProgressItem::Channel(channel) => channel.attention,
            InProgressItem::Card(card) => card.attention,
        }
    }

    pub(super) fn row(self) -> SelectionRow {
        match self.item {
            InProgressItem::Channel(channel) => SelectionRow::Channel(channel.id),
            InProgressItem::Card(card) => SelectionRow::Card(card.id),
        }
    }
}

/// Where the list draws a row, folded or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneRowPlace {
    /// Under its project: in the Attention list's main section, or in a
    /// project whose checkouts are hidden.
    Project(ProjectId),
    /// After the projects, among the panes outside all of them.
    OtherFolders,
    /// In the Attention list's Working section.
    InProgress,
}

/// Which section of the list holds `row`, before any project or the In
/// progress section is folded; `None` when the list does not draw it, under
/// the current filter and search.
pub fn pane_row_place(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
    row: SelectionRow,
) -> Option<PaneRowPlace> {
    filtered_projects(
        &model.projects,
        model.project_menus(),
        &state.nav,
        state.drawn_followed_card(),
        compact,
    )
    .iter()
    .find(|project| match row {
        SelectionRow::Card(card) => project.cards.iter().any(|row| row.id == card),
        SelectionRow::Channel(channel) => project.channels.iter().any(|row| row.id == channel),
        SelectionRow::Bot(bot) => project.bots.iter().any(|row| row.id == bot),
        SelectionRow::Project(_) | SelectionRow::Worktree(..) => false,
    })
    .map(|project| PaneRowPlace::Project(project.project.id))
    .or_else(|| {
        other_folder_rows(&model.other_folders, &state.nav, compact)
            .into_iter()
            .any(|card| SelectionRow::Card(card.id) == row)
            .then_some(PaneRowPlace::OtherFolders)
    })
    .or_else(|| {
        in_progress_rows(&model.projects, &model.other_folders, &state.nav, compact)
            .into_iter()
            .any(|candidate| candidate.row() == row)
            .then_some(PaneRowPlace::InProgress)
    })
}

/// The Attention list's "Working" rows, in project order and then each
/// project's own row order, and after those the panes of `other_folders`. A
/// row here is never also in the main list: that one holds whatever needs the
/// user or was dealt with there.
pub(super) fn in_progress_rows<'a>(
    projects: &'a [SidebarProject],
    other_folders: &'a [SidebarCard],
    nav: &NavigationListState,
    compact: bool,
) -> Vec<InProgressRow<'a>> {
    if nav.filter != SidebarFilter::Attention {
        return Vec::new();
    }
    let query = if compact && !nav.controls_expanded {
        fold("")
    } else {
        fold(nav.query.trim())
    };
    let mut rows = Vec::new();
    let reachable = projects
        .iter()
        .filter(|project| project.stand_in().is_none());
    for project in reachable.clone() {
        let project_matches = query.is_empty() || project.matches(query.as_ref());
        let matches =
            |title: &str| project_matches || search_score(title, query.as_ref()).is_some();
        rows.extend(
            channels_in_display_order(project.channels.iter().filter(|channel| {
                channel.deletion != Some(RowDeletion::Deleting)
                    && channel.attention.only_in_progress()
                    && !nav.lists_channel(channel)
                    && matches(&channel.folded_title)
            }))
            .into_iter()
            .map(|channel| InProgressRow {
                project: Some(project),
                item: InProgressItem::Channel(channel),
            }),
        );
        rows.extend(
            cards_in_display_order(
                project,
                nav.worktree_sort,
                project.panes.iter().filter(|card| {
                    card.attention.only_in_progress()
                        && !nav.lists_card(card)
                        && (project_matches
                            || card.search_rank(Some(project), query.as_ref()).is_some())
                }),
            )
            .into_iter()
            .map(|card| InProgressRow {
                project: Some(project),
                item: InProgressItem::Card(card),
            }),
        );
    }
    let outside = |card| InProgressRow {
        project: None,
        item: InProgressItem::Card(card),
    };
    rows.extend(
        other_folders
            .iter()
            .filter(|card| {
                card.attention.only_in_progress()
                    && !nav.lists_card(card)
                    && (query.is_empty() || card.search_rank(None, query.as_ref()).is_some())
            })
            .map(outside),
    );
    let Some(hold) = nav.list_hold.get().filter(|_| nav.in_progress_open) else {
        return rows;
    };
    // Held rows keep their slots whatever their agents have done since;
    // only a row that went, or is going, gives its slot up. One pass finds
    // them all, however many rows are held.
    let mut held = BTreeMap::new();
    for card in other_folders {
        let row = SelectionRow::Card(card.id);
        if hold.in_progress.contains(&row) {
            held.insert(row, outside(card));
        }
    }
    for project in reachable {
        let place = Some(project);
        for channel in &project.channels {
            let row = SelectionRow::Channel(channel.id);
            if channel.deletion != Some(RowDeletion::Deleting) && hold.in_progress.contains(&row) {
                let item = InProgressItem::Channel(channel);
                held.insert(
                    row,
                    InProgressRow {
                        project: place,
                        item,
                    },
                );
            }
        }
        for card in &project.panes {
            let row = SelectionRow::Card(card.id);
            if hold.in_progress.contains(&row) {
                let item = InProgressItem::Card(card);
                held.insert(
                    row,
                    InProgressRow {
                        project: place,
                        item,
                    },
                );
            }
        }
    }
    let live: Vec<_> = rows.into_iter().map(|row| (row.row(), row)).collect();
    hold.in_progress
        .arrange(
            |row| held.remove(row).map(|found| (*row, found)),
            live,
            |(row, _)| row,
        )
        .into_iter()
        .map(|(_, row)| row)
        .collect()
}

/// Every top-level destination the sidebar lists -- each project's worktrees
/// and then its channels -- in the order the reader sees them.
///
/// This supplies candidates for workspace history. Unvisited destinations use
/// the same fallback ordering as the rows rather than model storage order.
/// The active filter is deliberately not applied: a transient search must not
/// silently shrink what a keyboard shortcut can reach. A row being deleted is
/// passed over: it is on its way out and cannot be opened meanwhile.
pub fn workspace_cycle(model: &SidebarModel, state: &SidebarState) -> Vec<SidebarAction> {
    workspace_rows(model, state)
        .iter()
        .map(navigation::Current::open_action)
        .collect()
}

pub fn workspace_rows<'a>(
    model: &'a SidebarModel,
    state: &SidebarState,
) -> Vec<navigation::Current<'a>> {
    use navigation::Current;
    let mut destinations = Vec::new();
    for project in &model.projects {
        if project.kind == ProjectKind::Folder {
            destinations.push(Current::Project(project));
        }
        let first = destinations.len();
        destinations.extend(
            channels_in_display_order(&project.channels)
                .into_iter()
                .filter(|channel| channel.deletion != Some(RowDeletion::Deleting))
                .map(|channel| Current::Channel(project, channel)),
        );
        destinations.extend(
            all_worktrees_in_display_order(project, state.nav.worktree_sort)
                .into_iter()
                .filter(|worktree| worktree.deletion != Some(RowDeletion::Deleting))
                .map(|worktree| Current::Worktree(project, worktree)),
        );
        apply_navigation_order(
            &mut destinations[first..],
            &project.navigation_order,
            |row| match row {
                Current::Channel(_, channel) => {
                    crate::workspace_model::NavigationItem::Channel(channel.id)
                }
                Current::Worktree(_, worktree) => {
                    crate::workspace_model::NavigationItem::Worktree(worktree.path.clone())
                }
                _ => unreachable!(),
            },
        );
    }
    destinations
}

/// Case-folds a filter key. Entities store the result so the free-text filter
/// never folds a candidate while rendering.
pub(super) fn fold(value: &str) -> Box<str> {
    value.case_fold().collect::<String>().into_boxed_str()
}

/// Match names first; ordered abbreviations allow narrow searches without
/// allocating another folded candidate on each frame.
pub(super) fn search_score(candidate: &str, query: &str) -> Option<usize> {
    crate::search_match::score(candidate, query)
}

/// Ranges in the displayed spelling, including full Unicode case-fold
/// expansions. For example, `ss` highlights the single character `ß`.
pub(super) fn search_highlight_ranges(label: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let query: Vec<_> = query.trim().case_fold().collect();
    if query.is_empty() {
        return Vec::new();
    }
    let folded: Vec<_> = label
        .char_indices()
        .flat_map(|(start, ch)| {
            let range = start..start + ch.len_utf8();
            ch.to_string()
                .case_fold()
                .map(move |folded| (folded, range.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let contiguous = folded
        .windows(query.len())
        .position(|window| window.iter().map(|(ch, _)| ch).eq(query.iter()));
    let mut ranges = Vec::new();
    if let Some(start) = contiguous {
        ranges.extend(
            folded[start..start + query.len()]
                .iter()
                .map(|(_, range)| range.clone()),
        );
    }
    // Subsequence matching is useful for discovery, but scattered emphasis is
    // noise: only a contiguous match earns visual highlighting.
    let mut merged: Vec<std::ops::Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(previous) = merged.last_mut()
            && previous.end >= range.start
        {
            previous.end = previous.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

/// A row's label, fading where its row runs out of room, with the search's
/// match in it set in bold and the accent colour. It shrinks to its text, so
/// whatever follows it in the row takes the room that is left.
pub(super) fn search_text(
    label: &str,
    query: &str,
    size: f32,
    class: theme::Text,
    weight: TitleWeight,
) -> crate::ui_controls::FadeText<'static> {
    crate::ui_controls::fade_text(label.to_owned())
        .size(size)
        .line_height(cosmic::iced::widget::text::LineHeight::Absolute(
            ROW_TEXT_LINE.into(),
        ))
        .font(search_label_font(weight))
        .class(class)
        .highlight(
            &search_highlight_ranges(label, query),
            theme::Text::Custom(design::accent_text),
        )
}

/// What a row draws of its name, for a tooltip that says only what the row
/// leaves out: the name itself only where the row has no room for all of it.
#[derive(Clone, Default)]
pub(super) struct NameShown(std::rc::Rc<std::cell::Cell<bool>>);

impl NameShown {
    /// For a row that draws no name, as the rail's rows do.
    pub(super) fn none() -> Self {
        Self(std::rc::Rc::new(std::cell::Cell::new(true)))
    }

    pub(super) fn text(
        &self,
        text: crate::ui_controls::FadeText<'static>,
    ) -> crate::ui_controls::FadeText<'static> {
        text.reports_cut(self.0.clone())
    }

    /// `tip` without the `name` it starts with, where the row shows that.
    pub(super) fn beyond<'a>(&self, tip: &'a str, name: &str) -> &'a str {
        if self.0.get() {
            return tip;
        }
        match tip.strip_prefix(name) {
            Some(rest)
                if rest.is_empty() || rest.starts_with(['\n']) || rest.starts_with(" · ") =>
            {
                rest.trim_start_matches([' ', '·', '\n'])
            }
            _ => tip,
        }
    }
}

/// A row's tooltip: beside the sidebar, clear of the rows around it, and only
/// what the row leaves out of `tip`, which starts with its `name`.
pub(super) fn beyond_name(
    control: impl Into<Element<'static, SidebarAction>>,
    shown: NameShown,
    name: String,
    tip: String,
    description: String,
) -> Element<'static, SidebarAction> {
    crate::interaction::tooltip_beside_worded_on_open(
        control,
        move || shown.beyond(&tip, &name).to_owned().into(),
        description,
    )
}

/// How strong a row's title is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TitleWeight {
    Row,
    /// A project's name.
    Heading,
}

/// A search label's font; its matches are set in its bold.
pub(super) fn search_label_font(weight: TitleWeight) -> cosmic::iced::Font {
    use cosmic::iced::font::Weight;
    cosmic::font::Font {
        weight: match weight {
            TitleWeight::Row => Weight::Normal,
            TitleWeight::Heading => Weight::Medium,
        },
        ..cosmic::font::default()
    }
}

pub(super) fn toggle_membership<T: Ord + Copy>(set: &mut BTreeSet<T>, value: T) {
    if !set.remove(&value) {
        set.insert(value);
    }
}

pub(super) fn stable_id(value: impl Into<String>) -> Id {
    Id::new(format!("sidebar.{}", value.into()))
}

/// The worktree's or folder's directory name, or its whole path when it has
/// none.
pub(super) fn folder_name(key: &ActiveWorktreeKey) -> String {
    key.canonical_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| key.canonical_path.display().to_string())
}

pub(super) fn entity_id(kind: &str, id: impl std::fmt::Display) -> Id {
    stable_id(format!("{kind}.{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::WorktreeSort;
    use uuid::Uuid;

    fn make_worktree(
        seed: u128,
        path: &str,
        branch: Option<&str>,
        created_at: Option<i64>,
    ) -> SidebarWorktree {
        let mut wt = SidebarWorktree::new(
            WorktreeId::from_uuid(Uuid::from_u128(seed)),
            PathBuf::from(path),
            branch.map(str::to_owned),
            false,
            false,
            None,
            None,
            None,
        );
        wt.created_at_unix_ms = created_at;
        wt
    }

    fn naive_ranked(
        project: &SidebarProject,
        sort: WorktreeSort,
        query: &str,
        selected: Option<WorktreeId>,
        project_matches: bool,
    ) -> (Vec<WorktreeId>, Vec<usize>) {
        let prepared = crate::search_match::PreparedQuery::new(query);
        let rows: Vec<_> = project
            .worktrees
            .iter()
            .filter_map(|worktree| {
                let rank = worktree.search_rank_prepared(query, &prepared);
                if project_matches || selected == Some(worktree.id) || rank.is_some() {
                    Some((worktree, rank.unwrap_or(usize::MAX)))
                } else {
                    None
                }
            })
            .collect();
        let (worktrees, ranks) = sort_ranked_worktrees(project, sort, rows);
        (worktrees.into_iter().map(|wt| wt.id).collect(), ranks)
    }

    #[test]
    fn prefix_narrowing_and_cached_display_order_match_full_scan_across_sorts_and_queries() {
        let repo = PathBuf::from("/workspace/cagents");
        let mut worktrees = vec![make_worktree(
            1,
            "/workspace/cagents",
            Some("main"),
            Some(100),
        )];
        for index in 2u128..=80 {
            let branch = match index % 5 {
                0 => format!("feat/alpha-{index}"),
                1 => format!("fix/beta-{index}"),
                2 => format!("docs/gamma-{index}"),
                3 => format!("feat/zeta-{index}"),
                _ => format!("chore/delta-{index}"),
            };
            let path = if index == 42 {
                "/workspace/nested/special-path-only".to_owned()
            } else {
                format!("/workspace/wt/{index}")
            };
            let created = if index % 7 == 0 {
                None
            } else {
                Some(1_000 + ((index * 37) % 50) as i64)
            };
            worktrees.push(make_worktree(index, &path, Some(&branch), created));
        }
        let selected_unmatched = worktrees[20].id;
        let selected_matched = worktrees[5].id;
        let project = SidebarProject::new(
            ProjectId::from_uuid(Uuid::from_u128(999)),
            RepositoryId(Uuid::from_u128(998)),
            "cagents".to_owned(),
            repo,
            worktrees,
            Vec::new(),
        );

        let queries = [
            "f",
            "fe",
            "feat",
            "feat/a",
            "feat/alpha",
            "feat/a",
            "f",
            "nested",
            "nested/",
            "nested/spec",
            "nested/special",
            "zzz-none",
        ];

        for sort in [
            WorktreeSort::Alphabetical,
            WorktreeSort::Newest,
            WorktreeSort::Oldest,
        ] {
            // Verify unfiltered display order matches `worktrees_in_display_order`.
            let expected_all: Vec<_> =
                worktrees_in_display_order(&project, sort, &project.worktrees)
                    .into_iter()
                    .map(|wt| wt.id)
                    .collect();
            let actual_all: Vec<_> = all_worktrees_in_display_order(&project, sort)
                .into_iter()
                .map(|wt| wt.id)
                .collect();
            assert_eq!(actual_all, expected_all, "sort={sort:?}");

            for project_matches in [false, true] {
                for selected in [None, Some(selected_unmatched), Some(selected_matched)] {
                    for query in queries {
                        let prepared = crate::search_match::PreparedQuery::new(query);
                        let (actual_wts, actual_ranks) = rank_worktrees_in_display_order(
                            &project,
                            sort,
                            query,
                            &prepared,
                            selected,
                            project_matches,
                        );
                        let actual_ids: Vec<_> = actual_wts.into_iter().map(|wt| wt.id).collect();
                        let (expected_ids, expected_ranks) =
                            naive_ranked(&project, sort, query, selected, project_matches);
                        assert_eq!(
                            actual_ids, expected_ids,
                            "sort={sort:?} project_matches={project_matches} selected={selected:?} query={query:?}"
                        );
                        assert_eq!(
                            actual_ranks, expected_ranks,
                            "sort={sort:?} project_matches={project_matches} selected={selected:?} query={query:?}"
                        );
                    }
                }
            }
        }

        // Verify monotonic prefix extension narrows the candidate count and avoids resorting.
        let sort = WorktreeSort::Newest;
        let q0 = "feat";
        let p0 = crate::search_match::PreparedQuery::new(q0);
        let _ = rank_worktrees_in_display_order(&project, sort, q0, &p0, None, false);

        // Introducing '/' enables path-fallback matching, so it safely rescans.
        let q1 = "feat/";
        let p1 = crate::search_match::PreparedQuery::new(q1);
        let _ = rank_worktrees_in_display_order(&project, sort, q1, &p1, None, false);

        let sorts_before = WORKTREE_DISPLAY_ORDER_SORTS.with(std::cell::Cell::get);
        let scores_before = WORKTREE_SEARCH_SCORES.with(std::cell::Cell::get);
        let q2 = "feat/alpha";
        let p2 = crate::search_match::PreparedQuery::new(q2);
        let (matched, _) = rank_worktrees_in_display_order(&project, sort, q2, &p2, None, false);
        assert!(!matched.is_empty());
        assert_eq!(
            WORKTREE_DISPLAY_ORDER_SORTS.with(std::cell::Cell::get),
            sorts_before,
            "display order must be reused from cache"
        );
        let narrowed_scores = WORKTREE_SEARCH_SCORES.with(std::cell::Cell::get) - scores_before;
        assert!(
            narrowed_scores < project.worktrees.len(),
            "prefix extension scored {narrowed_scores} of {} worktrees",
            project.worktrees.len()
        );

        // Exact repeat query does zero scoring.
        let scores_before = WORKTREE_SEARCH_SCORES.with(std::cell::Cell::get);
        let _ = rank_worktrees_in_display_order(&project, sort, q2, &p2, None, false);
        assert_eq!(
            WORKTREE_SEARCH_SCORES.with(std::cell::Cell::get),
            scores_before,
            "identical repeat query must hit cache with zero scoring"
        );
    }
}
