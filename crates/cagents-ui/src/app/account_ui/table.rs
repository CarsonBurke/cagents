//! The Accounts pane: every account as one row of a table grouped by
//! provider, with each window’s usage figure, and the controls to
//! add, choose, rename and remove accounts.
//!
//! The table follows the card's width rather than the window's: a column
//! the card has no room for is dropped, least useful first, instead of
//! squeezing every column into illegibility.

use std::cmp::Ordering;

use cagents_ui_accounts::forecast::{Verdict, WindowForecast};

use super::*;

/// How the rows of each provider are ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sort {
    /// The account with the most left in its headline window first: the one
    /// to start the next conversation on.
    #[default]
    Headroom,
    /// The account whose headline window resets soonest first.
    Reset,
    Name,
}

impl Sort {
    const ALL: [Self; 3] = [Self::Headroom, Self::Reset, Self::Name];
    /// What the sort picker says for each order in [`Self::ALL`]: the order
    /// itself, so the closed picker reads as the order the rows are in.
    const LABELS: [&'static str; 3] = ["Most usage left first", "Soonest reset first", "By name"];
}

/// The pane's own interface state.
#[derive(Debug, Default)]
pub(in crate::app) struct Table {
    pub(in crate::app) sort: Sort,
    /// The row whose menu is open.
    pub(in crate::app) menu: Option<AccountId>,
    /// The row whose menu is asking to confirm a removal.
    pub(in crate::app) confirm_remove: Option<AccountId>,
    /// How many open cards run on the account being removed.
    pub(in crate::app) confirm_in_use: usize,
    pub(in crate::app) add_menu: bool,
    pub(in crate::app) own_codex_config: bool,
    /// The row being renamed, and the name typed so far.
    pub(in crate::app) rename: Option<(AccountId, String)>,
    /// A provider home to link, and the path entered so far.
    pub(in crate::app) link: Option<(Provider, String)>,
    pub(in crate::app) linking: bool,
    /// The provider whose accounts alone are shown, or every provider's.
    pub(in crate::app) filter: Option<Provider>,
    /// How far back and ahead the pooled charts reach.
    pub(in crate::app) range: forecast::ChartRange,
}

impl Table {
    pub(in crate::app) fn close_popups(&mut self) {
        self.menu = None;
        self.confirm_remove = None;
        self.add_menu = false;
    }

    pub(in crate::app) fn has_popup(&self) -> bool {
        self.menu.is_some() || self.add_menu || self.rename.is_some() || self.link.is_some()
    }

    /// Closes the innermost thing open, as Escape does: a popup, and
    /// otherwise a rename in progress.
    pub(in crate::app) fn escape(&mut self) {
        if self.menu.is_some() || self.add_menu {
            self.close_popups();
        } else if !self.linking {
            self.rename = None;
            self.link = None;
        }
    }

    /// Lets go of rows whose account is gone.
    pub(in crate::app) fn forget_missing(&mut self, exists: impl Fn(&AccountId) -> bool) {
        if self.menu.as_ref().is_some_and(|id| !exists(id)) {
            self.menu = None;
        }
        if self.confirm_remove.as_ref().is_some_and(|id| !exists(id)) {
            self.confirm_remove = None;
        }
        if self.rename.as_ref().is_some_and(|(id, _)| !exists(id)) {
            self.rename = None;
        }
    }
}

/// Add account, which opens the menu of ways to add one.
pub(in crate::app) fn add_id() -> widget::Id {
    widget::Id::new("accounts.add")
}

/// An account row's actions control.
pub(in crate::app) fn menu_id(account: &AccountId) -> widget::Id {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    account.hash(&mut hasher);
    widget::Id::new(format!("accounts.menu.{:016x}", hasher.finish()))
}

pub(in crate::app) fn rename_id() -> widget::Id {
    widget::Id::new("accounts.rename")
}

pub(in crate::app) fn link_id() -> widget::Id {
    widget::Id::new("accounts.link-home")
}

pub(super) fn scroll_id() -> widget::Id {
    widget::Id::new("accounts.scroll")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    Plan,
    Session,
    Weekly,
    /// Whether the weekly allowance lasts until its reset at the recent
    /// pace, or when it runs out.
    Lasts,
    Model,
    Credits,
    Status,
    Updated,
}

const GUTTER: f32 = space::L;
const COLUMN_SPACING: f32 = space::M;
const ACCOUNT_MIN_WIDTH: f32 = 180.0;
const ACTIONS_WIDTH: f32 = design::COMPACT_CONTROL_SIZE * 2.0 + design::GRID_UNIT;
const USAGE_WIDTH: f32 = 128.0;
const NARROW_USAGE_WIDTH: f32 = 96.0;
/// The widest the table grows: past this a row is a long way to read
/// across, and there is nothing more to show.
const MAX_WIDTH: f32 = 1_320.0;

impl Column {
    /// Every optional column, in the order the table drops them as it
    /// narrows: when an account was checked matters least, and what it has
    /// left this session and this week matters most.
    const DROP_ORDER: [Self; 6] = [
        Self::Updated,
        Self::Credits,
        Self::Model,
        Self::Plan,
        Self::Status,
        Self::Lasts,
    ];
    /// Left to right.
    const ORDER: [Self; 8] = [
        Self::Plan,
        Self::Session,
        Self::Weekly,
        Self::Lasts,
        Self::Model,
        Self::Credits,
        Self::Status,
        Self::Updated,
    ];

    /// The columns that hold an account's usage figures, or what follows
    /// from them, which a provider that reports none has nothing to put in.
    const USAGE: [Self; 5] = [
        Self::Session,
        Self::Weekly,
        Self::Lasts,
        Self::Model,
        Self::Credits,
    ];

    /// Whether `account` has something to show in this column. A column no
    /// listed account has anything for is left out rather than drawn as a
    /// line of dashes.
    fn shows(self, state: &State, account: &AccountState) -> bool {
        let window = |kind| figures(account).and_then(|snapshot| window_of(snapshot, kind));
        // Model pools take the room of the session and weekly columns, the
        // periods their own allowances run over.
        let pooled = !model_pools_of(account).is_empty();
        match self {
            Self::Plan => account.plan().is_some(),
            Self::Session => pooled || window(account::WindowKind::Session).is_some(),
            Self::Weekly => pooled || window(account::WindowKind::Weekly).is_some(),
            Self::Model => window(account::WindowKind::Scoped).is_some(),
            Self::Credits => figures(account).is_some_and(|snapshot| snapshot.credits.is_some()),
            // A forecast with nothing worth stating, such as one from an
            // old reading, draws a dash; a device without usage history has
            // no pace forecasts to tabulate.
            Self::Lasts => {
                !state.forecasts.history_unavailable
                    && weekly_forecast(state, account)
                        .is_some_and(|weekly| !matches!(weekly.verdict, Verdict::Stale))
            }
            // A healthy account, checked lately, is the usual case: its
            // status and the time of its reading say nothing a reader acts
            // on, so the columns are there only for an account that is not.
            Self::Status => !routine(account),
            // A failed check is the Status column's to say; the time of a
            // reading matters once the reading is old.
            Self::Updated => old_reading(account, state.now_ms),
        }
    }

    fn width(self, usage: f32) -> f32 {
        match self {
            Self::Plan => 72.0,
            Self::Session | Self::Weekly | Self::Model => usage,
            Self::Credits => 112.0,
            Self::Lasts => 120.0,
            Self::Status => 88.0,
            Self::Updated => 64.0,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Plan => "Plan",
            Self::Session => "Session",
            Self::Weekly => "Weekly",
            Self::Model => "Model weekly",
            Self::Credits => "Extra usage",
            // The weekly allowance's, beside a session that may be the
            // nearer limit.
            Self::Lasts => "Week lasts",
            Self::Status => "Status",
            Self::Updated => "Updated",
        }
    }
}

/// Which columns a table `width` wide shows, and how wide a usage cell is.
#[derive(Debug, Clone, PartialEq)]
struct Layout {
    columns: Vec<Column>,
    usage: f32,
    /// Too narrow for a row of columns: each account's figures go on a
    /// line of their own under its name, each titled.
    stacked: bool,
    /// Too narrow for the pane's title beside its controls.
    compact_toolbar: bool,
}

/// Below this the pane's title goes above its controls.
const TOOLBAR_MIN_WIDTH: f32 = 520.0;

#[cfg(test)]
fn layout(width: f32) -> Layout {
    layout_of(width, &Column::ORDER)
}

/// [`Layout`] for a table of the `shown` columns, `width` wide.
fn layout_of(width: f32, shown: &[Column]) -> Layout {
    let available = width.min(MAX_WIDTH) - 2.0 * GUTTER;
    let needed = |columns: &[Column], usage: f32| {
        ACCOUNT_MIN_WIDTH
            + ACTIONS_WIDTH
            + columns
                .iter()
                .map(|column| column.width(usage) + COLUMN_SPACING)
                .sum::<f32>()
            + COLUMN_SPACING
    };
    let compact_toolbar = available < TOOLBAR_MIN_WIDTH;
    let mut columns = Column::ORDER
        .into_iter()
        .filter(|column| shown.contains(column))
        .collect::<Vec<_>>();
    for drop in Column::DROP_ORDER {
        if needed(&columns, USAGE_WIDTH) <= available {
            return Layout {
                columns,
                usage: USAGE_WIDTH,
                stacked: false,
                compact_toolbar,
            };
        }
        columns.retain(|column| *column != drop);
    }
    let (usage, stacked) = if needed(&columns, USAGE_WIDTH) <= available {
        (USAGE_WIDTH, false)
    } else if needed(&columns, NARROW_USAGE_WIDTH) <= available {
        (NARROW_USAGE_WIDTH, false)
    } else {
        (NARROW_USAGE_WIDTH, true)
    };
    Layout {
        columns,
        usage,
        stacked,
        compact_toolbar,
    }
}

/// One cell of a table line.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Slot {
    Column(Column),
    /// The usage columns as one cell, for a provider that reports no usage
    /// or reports it by model pool while it has no figures: the cell says
    /// what the dashes it replaces could not.
    Usage {
        width: f32,
    },
    /// The usage columns' room shared between model pools: the figures of
    /// the group's `index`th pool.
    Pool {
        index: usize,
        width: f32,
    },
}

impl Slot {
    /// The title over this cell, for a group whose model pools are `pools`.
    fn title<'a>(self, pools: &[&'a str]) -> &'a str {
        match self {
            Self::Column(column) => column.title(),
            Self::Usage { .. } => "Usage",
            Self::Pool { index, .. } => pools.get(index).copied().unwrap_or("Usage"),
        }
    }

    fn width(self, layout: &Layout) -> f32 {
        match self {
            Self::Column(column) => column.width(layout.usage),
            Self::Usage { width } | Self::Pool { width, .. } => width,
        }
    }
}

/// The cells `provider`'s lines are laid out in, for a group whose model
/// pools are `pools`: the layout's columns, with the usage columns of a
/// provider that reports no usage joined into one, and those of one that
/// reports it by model pool shared among its pools, so its plan and status
/// still line up with every other provider's.
fn slots(layout: &Layout, provider: Provider, pools: usize) -> Vec<Slot> {
    let pooled = account::limits_expected(provider);
    if account::reports_usage_limits(provider) && !pooled {
        return layout.columns.iter().copied().map(Slot::Column).collect();
    }
    let mut slots = Vec::with_capacity(layout.columns.len());
    for column in &layout.columns {
        if !Column::USAGE.contains(column) {
            slots.push(Slot::Column(*column));
            continue;
        }
        let width = column.width(layout.usage);
        match slots.last_mut() {
            Some(Slot::Usage { width: joined }) => *joined += COLUMN_SPACING + width,
            _ => slots.push(Slot::Usage { width }),
        }
    }
    if !pooled || pools == 0 {
        return slots;
    }
    // As many pools as fit at the narrowest a usage cell is drawn, sharing
    // the room evenly; the rest are in the popover, with every window.
    slots
        .into_iter()
        .flat_map(|slot| match slot {
            Slot::Usage { width } => {
                let fit = ((width + COLUMN_SPACING) / (NARROW_USAGE_WIDTH + COLUMN_SPACING))
                    .floor()
                    .max(1.0) as usize;
                let count = pools.min(fit);
                let share = (width - COLUMN_SPACING * (count - 1) as f32) / count as f32;
                (0..count)
                    .map(|index| Slot::Pool {
                        index,
                        width: share,
                    })
                    .collect()
            }
            slot => vec![slot],
        })
        .collect()
}

/// An account's figures, while they are figures rather than a state such
/// as signed out.
fn figures(account: &AccountState) -> Option<&UsageSnapshot> {
    account.usage().snapshot.as_ref().filter(|snapshot| {
        matches!(
            snapshot.status,
            UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
        )
    })
}

/// The tightest of an account's windows of `kind`. A model pool's windows
/// have cells of their own, under the pool's name.
fn window_of(snapshot: &UsageSnapshot, kind: account::WindowKind) -> Option<&UsageWindow> {
    account::tightest(
        snapshot
            .windows
            .iter()
            .filter(|window| window.kind == kind && account::model_pool(window).is_none()),
    )
}

/// The model pools an account's figures name, in the provider's order.
fn model_pools_of(account: &AccountState) -> Vec<&str> {
    let mut pools: Vec<&str> = Vec::new();
    for pool in figures(account)
        .into_iter()
        .flat_map(|snapshot| &snapshot.windows)
        .filter_map(account::model_pool)
    {
        if !pools.contains(&pool) {
            pools.push(pool);
        }
    }
    pools
}

/// The model pools any of a group's accounts names, each once: the group's
/// columns, where its provider reports allowances by pool.
fn model_pools(state: &State, provider: Provider) -> Vec<&str> {
    let mut pools: Vec<&str> = Vec::new();
    for account in state.of(provider).filter(|account| listed(state, account)) {
        for pool in model_pools_of(account) {
            if !pools.contains(&pool) {
                pools.push(pool);
            }
        }
    }
    pools
}

/// Which of a group's model `pools` get a column when only `fit` do: those
/// the group is nearest the end of, in the provider's order, so a pool
/// running out is never the one left to the popover.
fn tightest_pools<'s>(
    state: &State,
    provider: Provider,
    mut pools: Vec<&'s str>,
    fit: usize,
) -> Vec<&'s str> {
    if pools.len() <= fit {
        return pools;
    }
    let used = |pool: &str| {
        state
            .of(provider)
            .filter(|account| listed(state, account))
            .filter_map(figures)
            .flat_map(|snapshot| &snapshot.windows)
            .filter(|window| account::model_pool(window) == Some(pool))
            .map(|window| window.used)
            .fold(f32::NEG_INFINITY, f32::max)
    };
    let mut ranked = pools.clone();
    ranked.sort_by(|left, right| used(right).total_cmp(&used(left)));
    ranked.truncate(fit);
    pools.retain(|pool| ranked.contains(pool));
    pools
}

/// How one account compares with another under `sort`, ties broken by
/// name so the order never flickers between two equal rows.
fn order(state: &State, sort: Sort, left: &AccountState, right: &AccountState) -> Ordering {
    let name = |account: &AccountState| state.display_name(account).to_lowercase();
    let by_name = || name(left).cmp(&name(right));
    // Rows with no figures go last in either figure order.
    let last = |left: Option<f64>, right: Option<f64>, descending: bool| match (left, right) {
        (Some(left), Some(right)) => {
            let ordering = left.partial_cmp(&right).unwrap_or(Ordering::Equal);
            if descending {
                ordering.reverse()
            } else {
                ordering
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    // What its summaries lead with is left; an account whose windows have
    // all refilled since its check reads as unused, as they show it.
    let headroom = |account: &AccountState| {
        account
            .headline(state.now_ms)
            .map(|window| f64::from(window.left()))
            .or_else(|| account.refilled(state.now_ms).then_some(1.0))
    };
    match sort {
        Sort::Headroom => last(headroom(left), headroom(right), true).then_with(by_name),
        Sort::Reset => last(
            left.headline(state.now_ms)
                .and_then(|window| window.resets_at)
                .map(|reset| reset as f64),
            right
                .headline(state.now_ms)
                .and_then(|window| window.resets_at)
                .map(|reset| reset as f64),
            false,
        )
        .then_with(by_name),
        Sort::Name => by_name(),
    }
}

/// The columns some account listed under `providers` has something for.
/// Every group shares them, so a provider's plan and status line up with
/// the others'.
fn shown_columns(state: &State, providers: &[Provider]) -> Vec<Column> {
    Column::ORDER
        .into_iter()
        .filter(|column| {
            providers.iter().any(|provider| {
                state
                    .of(*provider)
                    .any(|account| listed(state, account) && column.shows(state, account))
            })
        })
        .collect()
}

/// Pane visibility is separate from a successful account or quota reading:
/// a system account whose check failed stays listed for its retry control,
/// unless discovery found its home or CLI missing.
pub(super) fn listed(state: &State, account: &AccountState) -> bool {
    let usage = account.usage();
    !account.account.is_system()
        || (usage.absent_since.is_none()
            && !state.cli_missing(account.account.provider)
            && (usage.present || usage.failure.is_some()))
}

/// The accounts the pane lists for `provider`, in `sort` order: every
/// account cagents added, and the system account where its CLI is set up or
/// its last check failed and the reader needs its retry control.
fn rows(state: &State, provider: Provider, sort: Sort) -> Vec<&AccountState> {
    let mut rows: Vec<&AccountState> = state
        .of(provider)
        .filter(|account| listed(state, account))
        .collect();
    rows.sort_by(|left, right| order(state, sort, left, right));
    rows
}

#[cfg(test)]
pub(super) fn providers_for_test(state: &State) -> Vec<Provider> {
    table_layout(state, 1_200.0).0
}

#[cfg(test)]
pub(super) fn row_ids_for_test(state: &State, provider: Provider) -> Vec<AccountId> {
    rows(state, provider, state.table.sort)
        .into_iter()
        .map(|account| account.id.clone())
        .collect()
}

pub(super) fn view(app: &Cagents) -> Element<'_, Message> {
    crate::ui_controls::responsive(move |size| table(app, size.width)).into()
}

/// The providers the pane has a group for, filter aside.
fn grouped_providers(state: &State) -> Vec<Provider> {
    Account::REPORTED
        .into_iter()
        .filter(|provider| state.uses(*provider))
        .filter(|provider| {
            // A provider accounts cannot be added to is listed only while it
            // reports some, or its record of them cannot be read.
            Account::PROVIDERS.contains(provider)
                || state.of(*provider).any(|account| listed(state, account))
                || (*provider == Provider::Omp && state.omp_problem().is_some())
        })
        .collect()
}

/// Each of `providers` that lists accounts, and how many: the filter's
/// choices.
fn provider_counts(state: &State, providers: &[Provider]) -> Vec<(Provider, usize)> {
    providers
        .iter()
        .map(|provider| {
            let count = state
                .of(*provider)
                .filter(|account| listed(state, account))
                .count();
            (*provider, count)
        })
        .filter(|(_, count)| *count > 0)
        .collect()
}

/// The provider the pane shows alone: the one the reader picked, while it
/// still lists accounts and another provider does too, so there is a
/// filter to undo it.
fn shown_filter(state: &State, counts: &[(Provider, usize)]) -> Option<Provider> {
    state
        .table
        .filter
        .filter(|only| counts.len() > 1 && counts.iter().any(|(provider, _)| provider == only))
}

/// The providers the pane has a group for under its filter, and the layout
/// their columns share at `width`.
fn table_layout(state: &State, width: f32) -> (Vec<Provider>, Layout) {
    let mut providers = grouped_providers(state);
    if let Some(only) = shown_filter(state, &provider_counts(state, &providers)) {
        providers.retain(|provider| *provider == only);
    }
    let layout = layout_of(width, &shown_columns(state, &providers));
    (providers, layout)
}

fn table(app: &Cagents, width: f32) -> Element<'_, Message> {
    let state = &app.account_ui;
    let (providers, layout) = table_layout(state, width);
    let every = grouped_providers(state);
    let counts = provider_counts(state, &every);
    let filtered = shown_filter(state, &counts).is_some();
    let project = app.accounts_project();
    let mut sections: Vec<Element<'_, Message>> = vec![toolbar(
        state,
        &layout,
        app.codex_browser_busy(),
        &every,
        &counts,
        project,
    )];
    if let Some((provider, path)) = &state.table.link {
        sections.push(link_form(state, *provider, path));
    }
    for provider in providers {
        sections.push(group(app, provider, &layout, project));
    }
    // Under a filter the pane is about one provider's accounts.
    if !filtered && let Some(turned_off) = turned_off(state) {
        sections.push(turned_off);
    }
    widget::scrollable(
        widget::container(
            widget::column::with_children(sections)
                .spacing(space::XL)
                .max_width(MAX_WIDTH),
        )
        .padding(Padding::from([space::L, GUTTER]))
        .center_x(Length::Fill),
    )
    .id(scroll_id())
    .direction(iced::widget::scrollable::Direction::Vertical(
        design::scrollbar(),
    ))
    .height(Length::Fill)
    .into()
}

/// The pane's title with its sort order and Add account, and under it what
/// the reader needs to know about where these accounts apply.
fn toolbar<'a>(
    state: &'a State,
    layout: &Layout,
    browser_busy: bool,
    providers: &[Provider],
    counts: &[(Provider, usize)],
    project: Option<(crate::model::ProjectId, &str, &Path)>,
) -> Element<'a, Message> {
    let action = |action| Message::AccountUi(action);
    let sort = crate::interaction::tooltip(
        crate::ui_controls::field::select(
            &Sort::LABELS[..],
            Sort::ALL.iter().position(|sort| *sort == state.table.sort),
            |index| Message::AccountUi(Action::Sort(Sort::ALL[index])),
        ),
        "Sort accounts",
    );
    let mut add_content: Vec<Element<'a, Message>> = vec![
        widget::icon(Icon::Plus.handle())
            .size(design::COMPACT_ICON_SIZE)
            .into(),
    ];
    // A card too narrow for columns has no room for the words either.
    if !layout.stacked {
        add_content.push(
            design::body("Add account")
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    let add_button = widget::button::custom(
        widget::row::with_children(add_content)
            .spacing(design::GRID_UNIT * 1.5)
            .align_y(Alignment::Center),
    )
    .name("Add account")
    .id(add_id())
    .selected(state.table.add_menu)
    .class(cosmic::theme::Button::Suggested)
    .padding([space::XS, space::M])
    .on_press(action(Action::AddMenu(!state.table.add_menu)));
    let add_button: Element<'a, Message> = if layout.stacked {
        crate::interaction::tooltip(add_button, "Add account")
    } else {
        add_button.into()
    };
    // With every provider accounts can be added to turned off there is
    // nothing to add.
    let add = Account::PROVIDERS
        .into_iter()
        .any(|provider| state.uses(provider))
        .then(|| {
            crate::ui_controls::popover(
                add_button,
                state.table.add_menu.then(|| add_menu(state, browser_busy)),
                widget::popover::Position::Bottom,
                crate::ui_controls::Close::new(
                    action(Action::AddMenu(false)),
                    add_id(),
                    |opener| action(Action::Escape(opener)),
                ),
            )
        });
    // The page title is the size of Settings' and says only which accounts
    // these are; what the pane is for needs no sentence of its own.
    let device = crate::device::selected();
    let title = design::display(match device {
        Some(device) => Cow::Owned(format!("Accounts on {}", device.name)),
        None => Cow::Borrowed("Accounts"),
    })
    .width(Length::Fill);
    let controls = |leading: Element<'a, Message>| -> Element<'a, Message> {
        widget::row::with_children([leading, sort].into_iter().chain(add))
            .spacing(space::M)
            .align_y(Alignment::Center)
            .into()
    };
    // A narrow pane gives the title its own line and puts the controls, at
    // the same right edge, under what it says.
    let (title_row, below) = if layout.compact_toolbar {
        (
            title.into(),
            Some(controls(
                iced::widget::Space::new().width(Length::Fill).into(),
            )),
        )
    } else {
        (controls(title.into()), None)
    };
    let mut header = vec![title_row];
    // Under the title, as in Settings: where these choices apply, and the
    // accounts this project uses.
    let descriptions = device
        .map(|_| Cow::Borrowed("Showing or hiding providers applies to this computer."))
        .into_iter()
        .chain(project.and_then(|project| project_accounts(state, providers, project)));
    for description in descriptions {
        header.push(
            iced::widget::Space::new()
                .height(design::rhythm::TITLE_TO_DESCRIPTION)
                .into(),
        );
        header.push(design::description(description).into());
    }
    if let Some(controls) = below {
        header.push(iced::widget::Space::new().height(space::M).into());
        header.push(controls);
    }
    // One provider's accounts need no filter.
    if counts.len() > 1 {
        header.push(iced::widget::Space::new().height(space::M).into());
        header.push(provider_chips(counts, shown_filter(state, counts)));
    }
    widget::column::with_children(header).into()
}

/// The filter's chips: every provider's accounts, or one provider's, each
/// with how many it lists.
fn provider_chips<'a>(
    counts: &[(Provider, usize)],
    shown: Option<Provider>,
) -> Element<'a, Message> {
    let chip = |label: &'static str, count: usize, choice: Option<Provider>, name: String| {
        crate::ui_controls::Segment::new(label, shown == choice)
            .count(count.to_string())
            .name(name)
            .on_press(Message::AccountUi(Action::Filter(choice)))
    };
    let total = counts.iter().map(|(_, count)| count).sum();
    let mut chips = vec![chip(
        "All",
        total,
        None,
        format!("Show every provider's accounts ({total})"),
    )];
    chips.extend(counts.iter().map(|(provider, count)| {
        chip(
            provider.label(),
            *count,
            Some(*provider),
            format!("Show only {} accounts ({count})", provider.label()),
        )
    }));
    crate::ui_controls::segmented_tabs(chips)
}

/// Which account the selected project uses for each provider it chose one
/// for, such as "atlas uses Work for Claude Code.", or `None` while it
/// uses the defaults. Choosing one is left to an account's menu.
fn project_accounts(
    state: &State,
    providers: &[Provider],
    (_, name, repository): (crate::model::ProjectId, &str, &Path),
) -> Option<Cow<'static, str>> {
    let chosen: Vec<String> = providers
        .iter()
        .filter_map(|provider| {
            state
                .of(*provider)
                .filter(|account| listed(state, account))
                .find(|account| {
                    state
                        .registry
                        .is_project_default(repository, &account.account)
                })
                .map(|account| format!("{} for {}", state.display_name(account), provider.label()))
        })
        .collect();
    let (last, rest) = chosen.split_last()?;
    let accounts = if rest.is_empty() {
        last.clone()
    } else {
        format!("{} and {last}", rest.join(", "))
    };
    Some(Cow::Owned(format!("{name} uses {accounts}.")))
}

/// The providers turned off in the settings, each with the way to turn it
/// back on, so the reader who turned one off here can find it again.
fn turned_off<'a>(state: &State) -> Option<Element<'a, Message>> {
    let providers: Vec<Provider> = state.turned_off().collect();
    if providers.is_empty() {
        return None;
    }
    let mut items: Vec<Element<'a, Message>> = vec![design::caption("Turned off").into()];
    items.extend(providers.into_iter().map(|provider| {
        widget::row::with_children(vec![
            widget::icon(crate::ui_controls::provider_icon(provider))
                .size(design::COMPACT_ICON_SIZE)
                .into(),
            design::caption(provider.label()).into(),
            crate::interaction::tooltip(
                widget::button::link("Turn on")
                    .font_size(design::TEXT_CAPTION as u16)
                    .padding(0)
                    .name(format!("Turn on {}", provider.label()))
                    .on_press(use_provider(provider, true)),
                format!(
                    "Offer {} again, list its accounts and check their usage",
                    provider.label()
                ),
            ),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into()
    }));
    Some(
        widget::row::with_children(items)
            .spacing(space::M)
            .align_y(Alignment::Center)
            .wrap()
            .into(),
    )
}

/// Turns `provider` on or off, as its switch in the settings does.
fn use_provider(provider: Provider, used: bool) -> Message {
    Message::SettingsChanged {
        field: SettingsField::UseProvider(provider),
        value: used.to_string(),
    }
}

/// The ways to add an account, for each provider in use that accounts can
/// be added to.
fn add_menu<'a>(state: &'a State, browser_busy: bool) -> Element<'a, Message> {
    let action = |action| Message::AccountUi(action);
    let missing = |provider| state.installed.get(&provider) == Some(&false);
    let device = crate::device::selected();
    let existing_home = |provider: Provider| -> Cow<'static, str> {
        match device {
            Some(device) => format!(
                "Use a {} login and history already on {}",
                provider.label(),
                device.name
            )
            .into(),
            None => format!(
                "Use a {} login and history already on this computer",
                provider.label()
            )
            .into(),
        }
    };
    let claude = state.uses(Provider::Claude);
    let codex = state.uses(Provider::Codex);
    let antigravity = state.uses(Provider::Antigravity);
    let mut items: Vec<Element<'a, Message>> = Vec::new();
    if claude {
        items.push(
            crate::ui_controls::popover_item(
                crate::ui_controls::provider_icon(Provider::Claude),
                if missing(Provider::Claude) {
                    "Install Claude"
                } else {
                    "Claude"
                },
                if missing(Provider::Claude) {
                    state.provider_settings_status(Provider::Claude)
                } else {
                    "Sign in with a Claude subscription".into()
                },
                action(if missing(Provider::Claude) {
                    Action::Install(Provider::Claude)
                } else {
                    Action::Add {
                        provider: Provider::Claude,
                        device: false,
                    }
                }),
            )
            .into(),
        );
    }
    if codex {
        items.push(
            crate::ui_controls::popover_item(
                crate::ui_controls::provider_icon(Provider::Codex),
                if missing(Provider::Codex) {
                    "Install Codex"
                } else {
                    "ChatGPT (Codex)"
                },
                if device.is_some() && missing(Provider::Codex) {
                    state.provider_settings_status(Provider::Codex)
                } else if device.is_some() {
                    "Sign in on another device with a one-time code".into()
                } else if browser_busy {
                    "A browser sign-in is pending; finish it or use a code".into()
                } else {
                    "Sign in through your browser".into()
                },
                action(Action::Add {
                    provider: Provider::Codex,
                    device: false,
                }),
            )
            .on_press_maybe((!browser_busy).then(|| {
                action(if missing(Provider::Codex) {
                    Action::Install(Provider::Codex)
                } else {
                    Action::Add {
                        provider: Provider::Codex,
                        device: false,
                    }
                })
            }))
            .into(),
        );
        if device.is_none() || !missing(Provider::Codex) {
            items.push(
                crate::ui_controls::popover_item(
                    crate::ui_controls::provider_icon(Provider::Codex),
                    "ChatGPT (Codex) with a code",
                    "Sign in on another device with a one-time code",
                    action(if missing(Provider::Codex) {
                        Action::Install(Provider::Codex)
                    } else {
                        Action::Add {
                            provider: Provider::Codex,
                            device: true,
                        }
                    }),
                )
                .into(),
            );
        }
    }
    if antigravity {
        items.push(
            crate::ui_controls::popover_item(
                crate::ui_controls::provider_icon(Provider::Antigravity),
                if missing(Provider::Antigravity) {
                    "Install Antigravity"
                } else {
                    "Antigravity"
                },
                if missing(Provider::Antigravity) {
                    state.provider_settings_status(Provider::Antigravity)
                } else {
                    "Sign in with a Google account".into()
                },
                action(if missing(Provider::Antigravity) {
                    Action::Install(Provider::Antigravity)
                } else {
                    Action::Add {
                        provider: Provider::Antigravity,
                        device: false,
                    }
                }),
            )
            .into(),
        );
    }
    if claude {
        items.push(
            crate::ui_controls::popover_item(
                crate::ui_controls::provider_icon(Provider::Claude),
                "Existing Claude home",
                existing_home(Provider::Claude),
                action(Action::LinkStart(Provider::Claude)),
            )
            .into(),
        );
    }
    if codex {
        items.push(
            crate::ui_controls::popover_item(
                crate::ui_controls::provider_icon(Provider::Codex),
                "Existing Codex home",
                existing_home(Provider::Codex),
                action(Action::LinkStart(Provider::Codex)),
            )
            .into(),
        );
    }
    if antigravity {
        items.push(
            crate::ui_controls::popover_item(
                crate::ui_controls::provider_icon(Provider::Antigravity),
                "Existing Antigravity home",
                existing_home(Provider::Antigravity),
                action(Action::LinkStart(Provider::Antigravity)),
            )
            .into(),
        );
    }
    items.push(design::horizontal_rule());
    if codex {
        items.push(
            crate::ui_controls::field::checkbox(state.table.own_codex_config)
                .label("Keep a separate Codex configuration")
                .on_toggle(|own| Message::AccountUi(Action::OwnCodexConfig(own)))
                .into(),
        );
    }
    items.push(
        design::caption(add_menu_note(claude, codex, antigravity))
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .into(),
    );
    widget::container(crate::ui_controls::pointer_moves_focus(
        widget::column::with_children(items).spacing(space::XXS),
    ))
    .width(300)
    .into()
}

/// What the add menu says about how new accounts relate to each other and to
/// the system login, for the providers it offers.
fn add_menu_note(claude: bool, codex: bool, antigravity: bool) -> String {
    let mut note = String::from("Logins stay separate.");
    match (claude, codex) {
        (true, true) => note.push_str(
            " Codex accounts can share preferences; new Claude accounts start with a copy of your preferences.",
        ),
        (true, false) => {
            note.push_str(" New Claude accounts start with a copy of your preferences.")
        }
        (false, true) => note.push_str(" Codex accounts can share preferences."),
        (false, false) => {}
    }
    if antigravity {
        note.push_str(" Each Antigravity account keeps its own conversations.");
    }
    note
}

fn link_form<'a>(state: &'a State, provider: Provider, path: &'a str) -> Element<'a, Message> {
    let name = provider.label();
    let title = match crate::device::selected() {
        Some(device) => format!("Use an existing {name} home on {}", device.name),
        None => format!("Use an existing {name} home"),
    };
    widget::container(
        widget::column::with_children(vec![
            design::heading(title).into(),
            design::caption("Choose the provider's home directory. Its login and session history stay where they are; removing this link will leave its files untouched.")
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            crate::ui_controls::field::text("Absolute path to the provider home", path)
                .secure(state.address_display.path(path) != path)
                .id(link_id())
                .on_input(|value| Message::AccountUi(Action::LinkInput(value)))
                .on_submit(|_| Message::AccountUi(Action::LinkCommit))
                .width(Length::Fill)
                .into(),
            widget::row::with_children(vec![
                crate::ui_controls::button::secondary("Cancel")
                    .on_press_maybe((!state.table.linking).then_some(Message::AccountUi(Action::LinkCancel)))
                    .into(),
                crate::ui_controls::button::primary("Use home")
                    .instead("Adding…", state.table.linking)
                    .on_press_maybe((!state.table.linking && !path.trim().is_empty()).then_some(Message::AccountUi(Action::LinkCommit)))
                    .into(),
            ])
            .spacing(space::S)
            .into(),
        ])
        .spacing(space::S),
    )
    .padding(space::M)
    .class(design::surface(Some(design::raised), [design::RADIUS_M; 4], true))
    .into()
}

fn group<'a>(
    app: &'a Cagents,
    provider: Provider,
    layout: &Layout,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    let rows = rows(state, provider, state.table.sort);
    let logins: Vec<&Login> = state
        .logins
        .iter()
        .filter(|login| login.provider == provider)
        .collect();
    let count = rows.len();
    let mut header = vec![
        widget::icon(crate::ui_controls::provider_icon(provider))
            .size(design::ROW_ICON_SIZE)
            .into(),
        design::heading(provider.label()).into(),
        design::caption(match count {
            1 => "1 account".to_owned(),
            count => format!("{count} accounts"),
        })
        .into(),
        iced::widget::Space::new().width(Length::Fill).into(),
    ];
    // A provider that isn't installed here and has no accounts is a line,
    // not a card: what it lacks, and the way to get it, in its header.
    let missing = state.installed.get(&provider) == Some(&false);
    if missing
        && count == 0
        && logins.is_empty()
        && (provider != Provider::Omp || state.omp_problem().is_none())
    {
        let notice = match crate::device::selected() {
            Some(device) => super::missing_device_cli(provider, &device.name),
            None => format!("{} isn’t installed", probe::cli_name(provider)),
        };
        // In place of "0 accounts".
        header[2] = crate::ui_controls::FadeText::caption(notice).into();
        if super::install_url(provider).is_some() {
            header.push(
                crate::ui_controls::button::secondary(format!("Install {}", provider.label()))
                    .on_press(Message::AccountUi(Action::Install(provider)))
                    .into(),
            );
        }
        header.push(
            crate::ui_controls::icon_button(Icon::Hide, format!("Turn off {}", provider.label()))
                .compact()
                .on_press(use_provider(provider, false))
                .into(),
        );
        return widget::container(
            widget::row::with_children(header)
                .spacing(space::S)
                .align_y(Alignment::Center),
        )
        .padding([0.0, ROW_INSET])
        .into();
    }
    if Account::PROVIDERS.contains(&provider) && !missing {
        header.push(
            crate::ui_controls::icon_button(
                Icon::Plus,
                format!(
                    "Add {} {} account",
                    article(provider, false),
                    provider.label()
                ),
            )
            .compact()
            .on_press(Message::AccountUi(Action::Add {
                provider,
                device: false,
            }))
            .into(),
        );
    }
    header.push(
        crate::ui_controls::icon_button(Icon::Hide, format!("Turn off {}", provider.label()))
            .compact()
            .on_press(use_provider(provider, false))
            .into(),
    );
    let header = widget::row::with_children(header)
        .spacing(space::S)
        .align_y(Alignment::Center);

    let pools = model_pools(state, provider);
    let fit = slots(layout, provider, pools.len())
        .iter()
        .filter(|slot| matches!(slot, Slot::Pool { .. }))
        .count();
    let pools = tightest_pools(state, provider, pools, fit);
    let mut lines: Vec<Element<'a, Message>> = Vec::new();
    if let Some(summary) = pool_summary(app, provider) {
        lines.push(summary);
        lines.push(design::horizontal_rule());
    }
    if (count > 0 || !logins.is_empty()) && !layout.stacked {
        lines.push(column_titles(layout, provider, &pools));
    }
    // Resolved once for the group, as it takes a look over every account.
    let starts = app.starts_new_work(provider);
    let next = app.most_to_spare(provider);
    for account in &rows {
        lines.push(design::horizontal_rule());
        lines.push(row(
            app,
            account,
            layout,
            &pools,
            project,
            starts.as_ref(),
            next,
        ));
    }
    for login in logins {
        lines.push(design::horizontal_rule());
        lines.push(login_row(login));
    }
    // A missing CLI stops every account of the provider, so the group says
    // so once, with its remedy, rather than each row reporting a failed check.
    if lines.is_empty() || missing {
        let notice = match state
            .omp_problem()
            .filter(|_| provider == Provider::Omp && lines.is_empty())
        {
            Some(problem) => format!(
                "{problem}, so the accounts {} keeps cannot be listed.",
                probe::cli_name(provider)
            ),
            None if missing => match crate::device::selected() {
                Some(device) => format!(
                    "{}. Install it there, then refresh Accounts.",
                    super::missing_device_cli(provider, &device.name)
                ),
                None => format!(
                    "{} CLI not found on PATH. Install it, then refresh Accounts.",
                    probe::cli_name(provider)
                ),
            },
            None => format!(
                "No {} account yet. {} signs in with its own login, in a terminal here.",
                provider.label(),
                probe::cli_name(provider),
            ),
        };
        if !lines.is_empty() {
            lines.push(design::horizontal_rule());
        }
        lines.push(
            widget::container(
                design::caption(notice).wrapping(cosmic::iced::widget::text::Wrapping::Word),
            )
            .padding([space::M, space::M])
            .into(),
        );
        if missing && super::install_url(provider).is_some() {
            lines.push(
                crate::ui_controls::button::primary(format!("Install {}", provider.label()))
                    .on_press(Message::AccountUi(Action::Install(provider)))
                    .into(),
            );
        }
    }
    widget::column::with_children(vec![
        // The provider's glyph and name stand on its accounts' glyph and
        // name columns inside the card beneath.
        widget::container(header).padding([0.0, ROW_INSET]).into(),
        widget::container(widget::column::with_children(lines))
            .width(Length::Fill)
            .class(design::surface(
                Some(design::raised),
                [design::RADIUS_M; 4],
                true,
            ))
            .into(),
    ])
    .spacing(space::S)
    .into()
}

/// A table line: the account cell filling what the fixed columns leave, the
/// fixed columns, and the actions.
fn line<'a>(
    account: Element<'a, Message>,
    cells: Vec<(f32, Element<'a, Message>)>,
    actions: Element<'a, Message>,
    height: f32,
) -> Element<'a, Message> {
    let mut items: Vec<Element<'a, Message>> = vec![
        widget::container(account)
            .width(Length::Fill)
            .center_y(Length::Fill)
            .into(),
    ];
    items.extend(cells.into_iter().map(|(width, cell)| {
        widget::container(cell)
            .width(width)
            .center_y(Length::Fill)
            .into()
    }));
    items.push(
        widget::container(actions)
            .width(ACTIONS_WIDTH)
            .align_x(iced::alignment::Horizontal::Right)
            .center_y(Length::Fill)
            .into(),
    );
    widget::container(
        widget::row::with_children(items)
            .spacing(COLUMN_SPACING)
            .height(height),
    )
    .padding([0.0, ROW_INSET])
    .into()
}

fn column_titles<'a>(layout: &Layout, provider: Provider, pools: &[&str]) -> Element<'a, Message> {
    line(
        design::caption("Account").into(),
        slots(layout, provider, pools.len())
            .into_iter()
            .map(|slot| (slot.width(layout), slot_title(slot, pools)))
            .collect(),
        iced::widget::Space::new().into(),
        design::ROW_HEIGHT,
    )
}

const ROW_HEIGHT: f32 = 52.0;
/// Where an account's name begins in its row: past the line's padding and
/// the provider icon before the name.
const NAME_INSET: f32 = ROW_INSET + design::ROW_ICON_SIZE as f32 + NAME_SPACING;
const NAME_SPACING: f32 = space::S;
/// From the card's edge to an account's icon.
const ROW_INSET: f32 = space::M;

/// A plan as its badge shows it under its provider's heading, which already
/// says whose plan it is: Antigravity's "Google AI Pro" is "Pro". The
/// badge's tooltip keeps the whole name.
fn short_plan(provider: Provider, plan: &str) -> &str {
    match provider {
        Provider::Antigravity => plan
            .strip_prefix("Google AI ")
            .filter(|tier| !tier.trim().is_empty())
            .unwrap_or(plan),
        _ => plan,
    }
}

fn dash<'a>() -> Element<'a, Message> {
    design::caption("—").into()
}

/// A cell's title: a pool's name, which the provider chooses, fades where
/// it does not fit rather than running into the next title.
fn slot_title<'a>(slot: Slot, pools: &[&str]) -> Element<'a, Message> {
    match slot {
        Slot::Pool { .. } => {
            crate::ui_controls::FadeText::caption(slot.title(pools).to_owned()).into()
        }
        _ => design::caption(slot.title(pools).to_owned()).into(),
    }
}

/// A model pool's cell: the window of it with least left, and every one of
/// its windows behind it.
fn pool_cell<'a>(
    pool: &str,
    snapshot: Option<&UsageSnapshot>,
    now: Millis,
    account: &AccountState,
    mode: AccountUsageDisplay,
) -> Element<'a, Message> {
    let windows: Vec<&UsageWindow> = snapshot
        .into_iter()
        .flat_map(|snapshot| &snapshot.windows)
        .filter(|window| account::model_pool(window) == Some(pool))
        .collect();
    let Some(lead) = account::tightest(windows.iter().copied()) else {
        return dash();
    };
    let now_seconds = unix_seconds(now);
    let tip = windows
        .iter()
        .fold(RichTip::new(pool.to_owned()), |tip, window| {
            let named = UsageWindow {
                label: account::window_name(window).to_owned(),
                ..(*window).clone()
            };
            tip.row(super::window_row(&named, mode, now_seconds))
        });
    crate::interaction::tooltip(usage_cell(Some(lead), now, account, mode), tip)
}

fn row<'a>(
    app: &'a Cagents,
    account: &'a AccountState,
    layout: &Layout,
    pools: &[&str],
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
    starts: Option<&StartsNewWork>,
    next: Option<&forecast::NextUp>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    let now = state.now_ms;
    let snapshot = figures(account);
    let stale = stale(account, now);
    let unread = snapshot.and_then(|snapshot| unread_limits(account.account.provider, snapshot));
    let cells = slots(layout, account.account.provider, pools.len())
        .into_iter()
        .map(|slot| {
            let column = match slot {
                Slot::Column(column) => column,
                Slot::Pool { index, .. } => {
                    let cell = pools.get(index).map_or_else(dash, |pool| {
                        pool_cell(pool, snapshot, now, account, app.settings.account_usage_display)
                    });
                    return (slot, (slot.width(layout), cell));
                }
                // Why there are no figures is said in full beneath the row.
                Slot::Usage { .. } if unread.is_some() => {
                    let cell = crate::ui_controls::FadeText::caption("Unavailable").into();
                    return (slot, (slot.width(layout), cell));
                }
                Slot::Usage { .. } if account::reports_usage_limits(account.account.provider) => {
                    return (slot, (slot.width(layout), dash()));
                }
                Slot::Usage { .. } => {
                    // Under the "Usage" title, this says what the five
                    // dashes it replaces could not.
                    let cell = crate::interaction::tooltip(
                        crate::ui_controls::FadeText::caption("Not reported"),
                        format!(
                            "{} has usage limits but doesn't report them, so cagents can't show how much is left.",
                            account.account.provider.label()
                        ),
                    );
                    return (slot, (slot.width(layout), cell));
                }
            };
            let cell = match column {
                Column::Plan => account.plan().map_or_else(dash, |plan| {
                    let label = account.plan_tooltip().expect("plan is present");
                    let badge = crate::ui_controls::bounded_badge(
                        short_plan(account.account.provider, &plan).to_owned(),
                        design::Tone::Themed(design::accent_color),
                        Column::Plan.width(layout.usage),
                    );
                    crate::interaction::tooltip(
                        crate::ui_controls::labelled(badge, label.plain()),
                        label,
                    )
                }),
                Column::Session => usage_cell(
                    snapshot.and_then(|snapshot| window_of(snapshot, account::WindowKind::Session)),
                    now,
                    account,
                    app.settings.account_usage_display,
                ),
                Column::Weekly => usage_cell(
                    snapshot.and_then(|snapshot| window_of(snapshot, account::WindowKind::Weekly)),
                    now,
                    account,
                    app.settings.account_usage_display,
                ),
                Column::Model => {
                    let window = snapshot
                        .and_then(|snapshot| window_of(snapshot, account::WindowKind::Scoped));
                    let cell = usage_cell(window, now, account, app.settings.account_usage_display);
                    match window {
                        Some(window) => crate::interaction::tooltip(cell, window.label.clone()),
                        None => cell,
                    }
                }
                Column::Credits => snapshot
                    .and_then(|snapshot| snapshot.credits.as_ref())
                    .map_or_else(dash, |credits| {
                        let summary = design::caption(credits.summary())
                            .wrapping(cosmic::iced::widget::text::Wrapping::None);
                        // Extra usage that is off is the usual case, and is
                        // read past like the dash of an empty cell.
                        if credits.enabled || credits.unlimited {
                            summary.class(cosmic::theme::Text::Default).into()
                        } else {
                            summary.into()
                        }
                    }),
                Column::Lasts => lasts_cell(weekly_forecast(state, account), now),
                Column::Status if routine(account) => blank(),
                Column::Status => status_badge(account),
                Column::Updated if !old_reading(account, now) => blank(),
                Column::Updated => account
                    .usage()
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| crate::ui_controls::recorded_ms(snapshot.observed_at))
                    .map_or_else(dash, |observed| {
                        let calendar = crate::ui_controls::Calendar::at_unix_ms(now);
                        let text = design::caption(calendar.compact(observed).text)
                            .wrapping(cosmic::iced::widget::text::Wrapping::None);
                        let text = if stale {
                            text.class(cosmic::theme::Text::Custom(design::warning_text))
                        } else {
                            text
                        };
                        crate::interaction::tooltip(
                            text,
                            format!("Updated {}", calendar.full(observed)),
                        )
                    }),
            };
            (slot, (slot.width(layout), cell))
        })
        .collect::<Vec<_>>();
    let content = if layout.stacked {
        stacked_row(
            account_cell(app, account, project, starts, next),
            // A figure titled on its own line says nothing when it is
            // blank: another row's status is no reason to title this one's.
            cells
                .into_iter()
                .filter(|(slot, _)| match slot {
                    Slot::Column(Column::Status) => !routine(account),
                    Slot::Column(Column::Updated) => old_reading(account, now),
                    _ => true,
                })
                .collect(),
            pools,
            actions(app, account, now, project),
        )
    } else {
        line(
            account_cell(app, account, project, starts, next),
            cells.into_iter().map(|(_, cell)| cell).collect(),
            actions(app, account, now, project),
            ROW_HEIGHT,
        )
    };
    // Keep the account and its controls in the same child slot when a
    // background check fails. The explanation can wrap below the fixed-height
    // row, including when the Status column has been dropped for space.
    // What the row has to say beyond its figures goes beneath it, under the
    // account's name, so it reads as part of this row rather than the next.
    let mut details: Vec<Element<'a, Message>> = Vec::new();
    // A card too narrow for the Lasts column keeps its verdict beneath,
    // except when the device cannot supply usage history at all.
    if !state.forecasts.history_unavailable
        && !layout.columns.contains(&Column::Lasts)
        && let Some(words) = weekly_forecast(state, account)
            .and_then(|weekly| forecast::verdict_words(weekly, unix_seconds(now) as u64))
    {
        let text = design::caption(words.line).wrapping(cosmic::iced::widget::text::Wrapping::Word);
        details.push(if words.warning {
            text.class(cosmic::theme::Text::Custom(design::warning_text))
                .into()
        } else {
            text.into()
        });
    }
    if let Some(resets) = app.usage_reset_controls(account) {
        details.push(resets.on_surface("accounts").view());
    }
    if let Some(reason) = unread {
        details.push(
            design::caption(reason)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
        );
    }
    // The group explains a missing CLI once, with the way to install it.
    if let Some(reason) = failure_caption(account, now)
        .filter(|_| state.installed.get(&account.account.provider) != Some(&false))
    {
        let line = design::caption(reason)
            .class(cosmic::theme::Text::Custom(design::warning_text))
            .wrapping(cosmic::iced::widget::text::Wrapping::Word);
        details.push(match &account.usage().failure {
            Some(failure) => {
                crate::interaction::tooltip(line, format!("Last check failed: {failure}"))
            }
            None => line.into(),
        });
    }
    let mut lines = vec![content];
    if !details.is_empty() {
        lines.push(
            widget::container(widget::column::with_children(details).spacing(space::S))
                .padding(Padding {
                    top: 0.0,
                    right: space::M,
                    bottom: space::M,
                    left: NAME_INSET,
                })
                .width(Length::Fill)
                .into(),
        );
    }
    widget::column::with_children(lines)
        .width(Length::Fill)
        .into()
}

/// A row for a card too narrow for columns: the account and its actions,
/// then its figures side by side beneath, each under its column's title.
fn stacked_row<'a>(
    account: Element<'a, Message>,
    cells: Vec<(Slot, (f32, Element<'a, Message>))>,
    pools: &[&str],
    actions: Element<'a, Message>,
) -> Element<'a, Message> {
    let figures = cells.into_iter().map(|(slot, (_, cell))| {
        widget::column::with_children(vec![slot_title(slot, pools), cell])
            .spacing(space::XS)
            .width(Length::Fill)
            .into()
    });
    widget::column::with_children(vec![
        line(account, Vec::new(), actions, ROW_HEIGHT),
        widget::container(
            widget::row::with_children(figures.collect::<Vec<_>>()).spacing(COLUMN_SPACING),
        )
        // In line with the name, as the resets and failures beneath are.
        .padding(Padding {
            top: 0.0,
            right: space::M,
            bottom: space::M,
            left: NAME_INSET,
        })
        .into(),
    ])
    .into()
}

fn account_cell<'a>(
    app: &'a Cagents,
    account: &'a AccountState,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
    starts: Option<&StartsNewWork>,
    next: Option<&forecast::NextUp>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    // A login whose records disagree is listed by the address it reports,
    // and the other one beneath it, so neither is cut off by the badges.
    let row_name = state.name(account, false);
    let renaming = state
        .table
        .rename
        .as_ref()
        .filter(|(id, _)| id == &account.id);
    let name: Element<'a, Message> = match renaming {
        Some((_, draft)) => {
            crate::ui_controls::field::text(state.display_name(account), draft.as_str())
                .secure(state.address_display.text(draft) != draft.as_str())
                .id(rename_id())
                .on_input(|text| Message::AccountUi(Action::RenameInput(text)))
                .on_submit(|_| Message::AccountUi(Action::RenameCommit))
                .width(Length::Fill)
                .into()
        }
        None => crate::ui_controls::fade_text(row_name.clone()).into(),
    };
    let mut badges: Vec<Element<'a, Message>> = Vec::new();
    if let Some((label, why)) = starts.and_then(|starts| starts.tag(&account.id))
        && renaming.is_none()
    {
        badges.push(crate::interaction::tooltip(
            crate::ui_controls::badge(label, design::Tone::Themed(design::muted_color)),
            why,
        ));
    }
    // The account with the most to spare wears it as a tag, as in the
    // popover's switcher, with the reason in its tooltip.
    if let Some(next) = next.filter(|next| next.account == account.id)
        && renaming.is_none()
    {
        badges.push(crate::interaction::tooltip(
            crate::ui_controls::badge("Most to spare", design::Tone::Themed(design::accent_color)),
            format!(
                "{}. Of the accounts work can start on, it has the most allowance left for the time until its reset. Set it as the default to start new chats on it.",
                next.caption(state.forecasts.accounts.get(&account.id))
            ),
        ));
    }
    if let Some((_, _, repository)) = project
        && state
            .registry
            .is_project_default(repository, &account.account)
        && renaming.is_none()
    {
        badges.push(crate::ui_controls::badge(
            "This project",
            design::Tone::Themed(design::accent_color),
        ));
    }
    if let Some(conflict) = state.login_conflict(account)
        && renaming.is_none()
    {
        let tone = match conflict {
            LoginConflict::Changed { .. }
            | LoginConflict::Disputed { .. }
            | LoginConflict::Contradicted { .. } => design::destructive_color,
            LoginConflict::SameHome { .. } | LoginConflict::SameLogin { .. } => {
                design::warning_color
            }
        };
        badges.push(crate::interaction::tooltip(
            crate::ui_controls::badge(conflict.label(), design::Tone::Themed(tone)),
            conflict.detail(),
        ));
    }
    let email = account.email(&state.registry);
    let mut subtitle: Vec<String> = Vec::new();
    if account.account.is_brokered() {
        // Its name already carries its address.
        subtitle.push(format!(
            "Kept by {}, which picks the login to use",
            probe::cli_name(account.account.provider)
        ));
    } else if let Some(email) = email {
        let email = state.display_address(email);
        let disputed = account
            .usage()
            .identity
            .as_ref()
            .and_then(|identity| identity.disputed_by.as_deref())
            .map(|other| state.display_address(other));
        match (email == row_name, disputed) {
            (true, None) => {}
            (true, Some(other)) => subtitle.push(format!("Also recorded as {other}")),
            (false, None) => subtitle.push(email.into_owned()),
            (false, Some(other)) => subtitle.push(format!("{email}, also recorded as {other}")),
        }
    }
    if account.account.is_system() {
        let own = format!("{}'s own login", probe::cli_name(account.account.provider));
        // An unnamed system login is already named for where it lives.
        if row_name != own {
            subtitle.push(own);
        }
    } else if account.account.is_linked() {
        // Where the home is matters when managing it, not when reading the
        // row: the path is in the tooltip.
        subtitle.push("Linked account".to_owned());
    }
    let home = account
        .account
        .is_linked()
        .then(|| account.account.resolved_home())
        .flatten()
        .map(|home| {
            state
                .address_display
                .path(&home.to_string_lossy())
                .into_owned()
        });
    if renaming.is_some() {
        subtitle =
            vec!["Enter to save, Escape to cancel. Leave empty for the default name.".into()];
    }
    // The badges stay beside the name, and a long name fades where they
    // begin rather than pushing them under the row's figures.
    let title = if badges.is_empty() {
        name
    } else {
        crate::ui_controls::trailing(
            name,
            widget::row::with_children(badges)
                .spacing(space::XS)
                .align_y(Alignment::Center),
            space::S,
        )
    };
    let mut lines: Vec<Element<'a, Message>> = vec![title];
    if !subtitle.is_empty() {
        let caption: Element<'a, Message> =
            crate::ui_controls::FadeText::caption(subtitle.join(" · ")).into();
        lines.push(match home.filter(|_| renaming.is_none()) {
            Some(home) => crate::interaction::tooltip(caption, format!("Home: {home}")),
            None => caption,
        });
    }
    widget::row::with_children(vec![
        widget::icon(crate::ui_controls::provider_icon(account.account.provider))
            .size(design::ROW_ICON_SIZE)
            .into(),
        widget::column::with_children(lines)
            .spacing(1)
            .width(Length::Fill)
            .into(),
    ])
    .spacing(NAME_SPACING)
    .align_y(Alignment::Center)
    .into()
}

/// A usage window as a table cell: its usage figure, reset time, and a bar
/// in the tone of how close the window is to its end.
fn usage_cell<'a>(
    window: Option<&UsageWindow>,
    now: Millis,
    account: &AccountState,
    mode: AccountUsageDisplay,
) -> Element<'a, Message> {
    let Some(window) = window else {
        return dash();
    };
    let figure = usage_figure(window.used, mode);
    let tone = account.usage_tone(window, now);
    let mut figures: Vec<Element<'a, Message>> = vec![
        design::caption(figure.text)
            .class(tone.text_class())
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
        iced::widget::Space::new().width(Length::Fill).into(),
    ];
    if let Some(countdown) = reset_countdown(window, now) {
        figures.push(
            design::caption(countdown)
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    widget::column::with_children(vec![
        widget::row::with_children(figures)
            .spacing(space::XS)
            .into(),
        crate::ui_controls::budget_bar(figure.fraction, tone.bar_tone()),
    ])
    .spacing(space::XS)
    .width(Length::Fill)
    .into()
}

/// How tall a provider's pooled chart is, axis labels included.
const POOL_CHART_HEIGHT: f32 = 168.0;

/// What a provider's accounts have left this week together, what runs out
/// first and how fast it drains, and the chart of both: the card's lead,
/// above its accounts. The account with the most to spare is tagged on its
/// own row, so the lead keeps to the pool.
fn pool_summary<'a>(app: &'a Cagents, provider: Provider) -> Option<Element<'a, Message>> {
    let state = &app.account_ui;
    let forecast = state.forecasts.providers.get(&provider)?;
    let pool = &forecast.pool;
    let now = unix_seconds(state.now_ms) as u64;
    let figure = usage_figure(1.0 - pool.left as f32, app.settings.account_usage_display);
    let outlook = forecast::pool_outlook(forecast, now, |id| {
        state.account(id).map(|account| state.name(account, false))
    });
    let tone = ChipTone::of_usage(UsageStatus::Ok, 1.0 - pool.left as f32);
    // The card's header counts its accounts; the pool says only which of
    // them it leaves out.
    let mut headline: Vec<Element<'a, Message>> = vec![
        design::heading(format!("{} this week", figure.text))
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
    ];
    if pool.unmeasured > 0 {
        headline.push(
            crate::interaction::tooltip(
                design::caption(format!("{} not measured", pool.unmeasured))
                    .wrapping(cosmic::iced::widget::text::Wrapping::None),
                "Accounts with no usage reading yet, signed out or turned off don't count toward the figure.",
            ),
        );
    }
    headline.push(iced::widget::Space::new().width(Length::Fill).into());
    // Older readings may fall within the other range, so the choice stays
    // wherever there are any, beside the figure the chart elaborates.
    if forecast.chart.is_some() || forecast.latest_reading.is_some() {
        headline.push(chart_range(state.table.range));
    }
    let mut parts: Vec<Element<'a, Message>> = vec![
        widget::row::with_children(headline)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
        widget::container(crate::ui_controls::budget_bar(
            figure.fraction,
            tone.bar_tone(),
        ))
        .max_width(320.0)
        .into(),
    ];
    if let Some(outlook) = outlook {
        let mut line: Vec<Element<'a, Message>> = Vec::new();
        if let Some(verdict) = outlook.verdict {
            let mut text = design::caption(verdict)
                .class(cosmic::theme::Text::Default)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word);
            if outlook.warning {
                text = text.class(cosmic::theme::Text::Custom(design::warning_text));
            }
            line.push(text.into());
        }
        if let Some(pace) = outlook.pace {
            line.push(
                design::caption(pace)
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
            );
        }
        // The pace follows the verdict where there is room, and goes
        // beneath it on a narrow card rather than being squeezed beside it.
        parts.push(
            widget::flex_row(line)
                .column_spacing(space::M as u16)
                .row_spacing(space::XXS as u16)
                .into(),
        );
    }
    match &forecast.chart {
        Some(chart) => parts.push(
            widget::container(crate::ui_controls::usage_chart(
                chart.clone(),
                POOL_CHART_HEIGHT,
            ))
            .padding([space::S, 0.0, 0.0, 0.0])
            .into(),
        ),
        None => {
            // An old history is not a new one: say when these accounts
            // were last read, rather than that their history starts now.
            let caption = if state.forecasts.history_unavailable {
                "Usage history isn't available from this device.".to_owned()
            } else {
                match forecast.latest_reading {
                    Some(at) => format!(
                        "No readings in the last {} days; last checked {}. The chart fills in as cagents checks these accounts.",
                        state.forecasts.range.seconds() / 86_400,
                        match (
                            jiff::Timestamp::from_second(at as i64),
                            jiff::Timestamp::from_second(now as i64),
                        ) {
                            (Ok(at), Ok(now)) =>
                                crate::ui_controls::Calendar::new(now, jiff::tz::TimeZone::system())
                                    .recent(at)
                                    .in_sentence(),
                            _ => "a while ago".to_owned(),
                        }
                    ),
                    None => {
                        "History starts now. The chart fills in as cagents checks these accounts."
                            .to_owned()
                    }
                }
            };
            parts.push(
                design::caption(caption)
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
            );
        }
    }
    Some(
        widget::container(widget::column::with_children(parts).spacing(space::S))
            .padding([space::M, space::M])
            .width(Length::Fill)
            .into(),
    )
}

/// How far back and ahead the pooled charts reach, to pick from.
fn chart_range<'a>(range: forecast::ChartRange) -> Element<'a, Message> {
    crate::ui_controls::segmented_compact(
        forecast::ChartRange::ALL
            .into_iter()
            .map(|choice| {
                crate::ui_controls::Segment::new(choice.label(), choice == range)
                    .name(format!("Chart {} back and ahead", choice.label()))
                    .on_press(Message::AccountUi(Action::ChartRange(choice)))
            })
            .collect(),
    )
}

/// The weekly forecast of `account`, once one is computed.
fn weekly_forecast<'s>(state: &'s State, account: &AccountState) -> Option<&'s WindowForecast> {
    state.forecasts.accounts.get(&account.id)?.weekly.as_ref()
}

/// Whether a weekly allowance lasts until its reset, as a table cell: the
/// verdict in a few words, and the range and reasoning in its tooltip.
fn lasts_cell<'a>(forecast: Option<&WindowForecast>, now: Millis) -> Element<'a, Message> {
    let Some(forecast) = forecast else {
        return dash();
    };
    let Some(verdict) = forecast::verdict_words(forecast, unix_seconds(now) as u64) else {
        return dash();
    };
    let mut text =
        design::caption(verdict.short).wrapping(cosmic::iced::widget::text::Wrapping::None);
    if verdict.warning {
        text = text.class(cosmic::theme::Text::Custom(design::warning_text));
    }
    crate::interaction::tooltip(text, verdict.detail)
}

/// Whether `account` stands as most do: its last check answered, with
/// figures that leave it usable, or its first check has yet to. A first
/// check is brief and usually ends that way, so it brings in no Status
/// column that would leave again a moment later, moving every row.
fn routine(account: &AccountState) -> bool {
    account.usage().failure.is_none()
        && account
            .usage()
            .snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.status == UsageStatus::Ok)
}

/// Whether `account`'s figures may no longer hold as of `now`: its last
/// check failed, or its reading is old or from before a reset.
fn stale(account: &AccountState, now: Millis) -> bool {
    account.usage().failure.is_some()
        || figures(account).is_some_and(|snapshot| is_stale(snapshot, now))
}

/// Whether `account` has figures, and they are old or from before a reset
/// as of `now`.
fn old_reading(account: &AccountState, now: Millis) -> bool {
    figures(account).is_some_and(|snapshot| is_stale(snapshot, now))
}

/// An empty cell, where a column has something to say of other rows but
/// not this one.
fn blank<'a>() -> Element<'a, Message> {
    iced::widget::Space::new().width(Length::Fill).into()
}

/// How an account stands, in a word and a tone.
fn status(account: &AccountState) -> (&'static str, fn(&cosmic::Theme) -> iced::Color) {
    if account.usage().failure.is_some() {
        return ("Check failed", design::warning_color);
    }
    let Some(snapshot) = &account.usage().snapshot else {
        return ("Checking", design::muted_color);
    };
    match snapshot.status {
        UsageStatus::Ok => ("Available", design::success_color),
        UsageStatus::Warning => ("Near limit", design::warning_color),
        UsageStatus::Limited if !account::reports_usage_limits(account.account.provider) => {
            ("No allowance", design::destructive_color)
        }
        UsageStatus::Limited => ("Limited", design::destructive_color),
        UsageStatus::NeedsLogin => ("Signed out", design::warning_color),
        UsageStatus::Unavailable => ("Unavailable", design::muted_color),
    }
}

/// A failed read does not invalidate the last figures, but they no longer
/// describe the outcome of the most recent check.
fn failure_caption(account: &AccountState, now: Millis) -> Option<String> {
    let failure = account.usage().failure.as_ref()?;
    // Remote transport diagnostics can be longer than the probe's own fixed
    // summaries. Bound the always-visible line to one a reader takes in at a
    // glance; the Status badge's tooltip carries the diagnostic in full.
    let mut chars = failure.chars();
    let mut detail: String = chars
        .by_ref()
        .take(120)
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    detail.truncate(detail.trim_end().len());
    detail.truncate(detail.trim_end_matches('.').len());
    if chars.next().is_some() {
        detail.push('…');
    }
    let figures = account.usage().snapshot.as_ref().is_some_and(|snapshot| {
        matches!(
            snapshot.status,
            UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited
        )
    });
    // The row's own refresh control, beside this, is the way to try again,
    // so the line says only what happened and what the figures are.
    let mut parts = vec![format!("Check failed: {detail}")];
    if figures {
        parts.push("showing the last figures".to_owned());
    }
    if account.schedule().in_flight(now) || account.queued.is_some() {
        parts.push("checking again…".to_owned());
    }
    Some(parts.join(" · "))
}

fn status_badge<'a>(account: &AccountState) -> Element<'a, Message> {
    let (label, tone) = status(account);
    let badge = crate::ui_controls::badge(label, design::Tone::Themed(tone));
    match (&account.usage().failure, &account.usage().snapshot) {
        (Some(failure), _) => {
            crate::interaction::tooltip(badge, format!("Last check failed: {failure}"))
        }
        (None, Some(snapshot)) if snapshot.status == UsageStatus::Unavailable => {
            match &snapshot.detail {
                Some(detail) => crate::interaction::tooltip(badge, detail.clone()),
                None => badge,
            }
        }
        _ => badge,
    }
}

fn actions<'a>(
    app: &'a Cagents,
    account: &'a AccountState,
    now: Millis,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    let open = state.table.menu.as_ref() == Some(&account.id);
    let removing = state.removing.contains(&account.id);
    let menu_button = crate::ui_controls::icon_button(Icon::More, "Account actions")
        .compact()
        .id(menu_id(&account.id))
        .on_press_maybe(
            (!removing).then(|| Message::AccountUi(Action::Menu(Some(account.id.clone())))),
        );
    // Omp names, signs in to and forgets its accounts itself, which leaves
    // nothing to do with one here but read it again. The space keeps its
    // refresh control in line with the other rows'.
    let menu: Element<'a, Message> = if account.account.is_brokered() {
        iced::widget::Space::new()
            .width(design::COMPACT_CONTROL_SIZE)
            .into()
    } else {
        crate::ui_controls::popover(
            menu_button,
            open.then(|| menu(app, account, project)),
            widget::popover::Position::Bottom,
            crate::ui_controls::Close::new(
                Message::AccountUi(Action::Menu(None)),
                menu_id(&account.id),
                |opener| Message::AccountUi(Action::Escape(opener)),
            ),
        )
    };
    let first: Element<'a, Message> = if removing {
        design::caption("Removing…").into()
    } else {
        refresh_control(account, now).into()
    };
    widget::row::with_children(vec![first, menu])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into()
}

/// The answers of the question forgetting `account` asks in its menu.
pub(in crate::app) fn forget_cancel_id(account: &AccountId) -> widget::Id {
    widget::Id::new(format!("account-forget/{account}/cancel"))
}

pub(in crate::app) fn forget_confirm_id(account: &AccountId) -> widget::Id {
    widget::Id::new(format!("account-forget/{account}/confirm"))
}

/// The menu item that asks it, where the keyboard returns when it is
/// dismissed.
pub(in crate::app) fn forget_item_id(account: &AccountId) -> widget::Id {
    widget::Id::new(format!("account-forget/{account}/ask"))
}

/// What removing an account does to the cards open on it.
fn in_use_warning<'a>(cards: usize, linked: bool) -> Element<'a, Message> {
    match cards {
        0 => iced::widget::Space::new().into(),
        count => design::caption(if linked {
            format!(
                "{count} open {} this home. The daemon refuses to forget it while a hosted process uses it.",
                if count == 1 { "card uses" } else { "cards use" }
            )
        } else {
            format!(
                "{count} open {} this account. Its processes, login and files are kept; managed account removal is unavailable.",
                if count == 1 { "card uses" } else { "cards use" },
            )
        })
        .wrapping(cosmic::iced::widget::text::Wrapping::Word)
        .into(),
    }
}

fn menu<'a>(
    app: &'a Cagents,
    account: &'a AccountState,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    let action = |action| Message::AccountUi(action);
    let id = &account.id;
    let content: Element<'a, Message> = if state.table.confirm_remove.as_ref() == Some(id) {
        let question = widget::column::with_children(vec![
            design::body(if account.account.can_forget() {
                format!("Forget {}?", state.display_name(account))
            } else {
                "Managed account removal is unavailable".into()
            })
            .into(),
            design::caption(if account.account.can_forget() {
                format!(
                    "This only removes the {} from cagents. Its login, sessions and files stay where they are.",
                    forget_noun(&account.account)
                )
            } else {
                "Managed accounts can't be removed yet. This one stays, with its login, conversations and files unchanged.".to_owned()
            })
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .into(),
            in_use_warning(state.table.confirm_in_use, account.account.can_forget()),
            widget::row::with_children(vec![
                iced::widget::Space::new().width(Length::Fill).into(),
                crate::ui_controls::button::secondary("Cancel")
                    .id(forget_cancel_id(id))
                    .on_press(action(Action::RemoveCancel))
                    .into(),
                crate::ui_controls::button::destructive(if account.account.can_forget() {
                    forget_label(&account.account)
                } else {
                    "Removal unavailable"
                })
                    .id(forget_confirm_id(id))
                    .on_press_maybe(account.account.can_forget().then(|| action(Action::RemoveConfirm(id.clone()))))
                    .into(),
            ])
            .spacing(space::S)
            .into(),
        ])
        .spacing(space::S)
        .padding(space::S);
        crate::app::dialog_ui::inline_question(
            crate::app::dialog_ui::Question::ForgetHome,
            question,
        )
    } else {
        let binds_shells = account::home_variable(account.account.provider).is_some();
        let mut items: Vec<Element<'a, Message>> = Vec::new();
        // While cagents chooses the account, the one it starts on can still
        // be set as the default, to stay on it.
        let chosen_default = state.registry.is_default(&account.account)
            && !state.registry.automatic(account.account.provider);
        if state.login_conflict(account).is_none() && !chosen_default {
            items.push(
                crate::ui_controls::popover_item(
                    Icon::Check,
                    "Set as default",
                    if binds_shells {
                        "New conversations and shell terminals use this account"
                    } else {
                        "New conversations use this account"
                    },
                    action(Action::SetDefault(id.clone())),
                )
                .into(),
            );
        }
        if let Some((project, _, repository)) = project {
            if state
                .registry
                .is_project_default(repository, &account.account)
            {
                items.push(
                    crate::ui_controls::popover_item(
                        Icon::Clear,
                        "Use global default for this project",
                        "Remove this project's account choice",
                        action(Action::ClearProjectDefault(
                            project,
                            account.account.provider,
                        )),
                    )
                    .into(),
                );
            } else if state.login_conflict(account).is_none() {
                items.push(
                    crate::ui_controls::popover_item(
                        Icon::Folder,
                        "Use for this project",
                        if binds_shells {
                            "New shells and conversations in every worktree of this project use this account"
                        } else {
                            "New conversations in every worktree of this project use this account"
                        },
                        action(Action::SetProjectDefault(project, id.clone())),
                    )
                    .into(),
                );
            }
        }
        if let Some(accept) = state.reported_login_action(account) {
            items.push(
                crate::ui_controls::button::secondary(state.reported_login_label(account))
                    .on_press(action(accept))
                    .into(),
            );
        }
        items.push(
            crate::ui_controls::popover_item(
                Icon::Terminal,
                "Sign in again",
                "Run the provider's login in a terminal",
                action(Action::SignIn(id.clone())),
            )
            .into(),
        );
        if account.account.provider == Provider::Codex && !crate::device::is_remote() {
            items.push(
                crate::ui_controls::popover_item(
                    Icon::Terminal,
                    "Sign in again with a code",
                    "Use a one-time code to sign in to this account without a local browser callback",
                    action(Action::SignInWithCode(id.clone())),
                )
                .into(),
            );
        }
        items.push(
            crate::ui_controls::popover_item(
                Icon::Changes,
                "Rename",
                "Give this account a name of your own",
                action(Action::Rename(id.clone())),
            )
            .into(),
        );
        if account.account.registry_key().is_some() {
            // Antigravity's homes are kept where they are, so a duplicate is
            // forgotten rather than archived.
            if account.account.provider != Provider::Antigravity
                && let Some(retained) = state.duplicate_to_keep(account)
            {
                items.push(
                    crate::ui_controls::popover_item(
                        Icon::Folder,
                        "Archive duplicate",
                        format!("Keep {}. Preserve this home's login, files and saved sessions. Link its home to restore it.", state.display_name(retained)),
                        action(Action::ArchiveDuplicate(id.clone())),
                    )
                    .into(),
                );
            }
            items.push(
                crate::ui_controls::popover_item(
                    Icon::Minus,
                    if account.account.can_forget() { forget_label(&account.account) } else { "Removal unavailable" },
                    if account.account.can_forget() {
                        format!("Forget this {} without changing its files", forget_noun(&account.account))
                    } else {
                        "Managed accounts can't be removed yet; its login, conversations and files are kept".to_owned()
                    },
                    action(Action::Remove(id.clone())),
                )
                .id(forget_item_id(id))
                .on_press_maybe(account.account.can_forget().then(|| action(Action::Remove(id.clone()))))
                .into(),
            );
        }
        crate::ui_controls::pointer_moves_focus(
            widget::column::with_children(items).spacing(space::XXS),
        )
    };
    widget::container(content).width(300).into()
}

/// What forgetting `account` removes from cagents: a linked home, or, for an
/// account cagents made, the account.
fn forget_noun(account: &Account) -> &'static str {
    if account.is_linked() {
        "home"
    } else {
        "account"
    }
}

fn forget_label(account: &Account) -> &'static str {
    if account.is_linked() {
        "Forget home"
    } else {
        "Forget account"
    }
}

/// What a pending sign-in's row says it is waiting for.
fn login_caption(login: &Login) -> &'static str {
    match login.phase {
        // Its home has been asked already, so the terminal has ended and
        // there is nothing left to finish in it: the wait is for the next ask.
        LoginPhase::Waiting if login.attempts > 0 => "Checking which account signed in…",
        LoginPhase::Waiting => "Finish signing in in the terminal. Closing it cancels.",
        LoginPhase::Verifying => "Checking which account signed in…",
        LoginPhase::Settling | LoginPhase::SaveWaiting => "Saving…",
        LoginPhase::Discarding | LoginPhase::DiscardWaiting => "Discarding…",
        LoginPhase::CallbackBlocked => account::login::PORT_BUSY,
        LoginPhase::PreparingCode(_) => "Preparing a code sign-in…",
        LoginPhase::CodeStarted => "Code sign-in started.",
        LoginPhase::DiscardFailed => "The unfinished sign-in could not be discarded.",
    }
}

fn login_row<'a>(login: &'a Login) -> Element<'a, Message> {
    let phase = login_caption(login);
    let account = widget::row::with_children(vec![
        if matches!(
            login.phase,
            LoginPhase::CallbackBlocked | LoginPhase::CodeStarted | LoginPhase::DiscardFailed
        ) {
            widget::icon(Icon::Warning.handle())
                .size(design::ROW_ICON_SIZE)
                .into()
        } else {
            crate::ui_controls::activity_spinner(
                f32::from(design::ROW_ICON_SIZE),
                design::accent_color,
            )
        },
        widget::column::with_children(vec![
            design::body(format!("New {} account", login.provider.label())).into(),
            crate::interaction::tooltip(crate::ui_controls::FadeText::caption(phase), phase),
        ])
        .spacing(1)
        .width(Length::Fill)
        .into(),
    ])
    .spacing(design::GRID_UNIT * 2.5)
    .align_y(Alignment::Center)
    .into();
    let cancel = || Message::AccountUi(Action::CancelLogin(login.key));
    let action: Element<'a, Message> = if login.phase.can_dismiss_blocked() {
        let use_code = (login.phase == LoginPhase::CallbackBlocked).then(|| {
            Message::AccountUi(if crate::device::is_remote() {
                Action::Add {
                    provider: Provider::Codex,
                    device: true,
                }
            } else {
                Action::UseCodeForBlockedLogin(login.key)
            })
        });
        // Keep Dismiss in place when Use code is disabled under the pointer.
        widget::row::with_children(vec![
            crate::ui_controls::button::quiet("Use code")
                .on_press_maybe(use_code)
                .into(),
            crate::ui_controls::icon_button(Icon::Close, "Dismiss failed sign-in")
                .compact()
                .on_press(cancel())
                .into(),
        ])
        .into()
    } else if login.phase == LoginPhase::DiscardFailed {
        crate::ui_controls::icon_button(Icon::Refresh, "Retry discard")
            .compact()
            .on_press(cancel())
            .into()
    } else if login.phase == LoginPhase::Waiting {
        crate::ui_controls::icon_button(Icon::Close, "Cancel sign-in")
            .compact()
            .on_press(cancel())
            .into()
    } else {
        iced::widget::Space::new().into()
    };
    line(account, Vec::new(), action, ROW_HEIGHT)
}

#[cfg(test)]
pub(in crate::app) mod tests {
    use super::*;

    #[test]
    fn a_blocked_login_row_sends_use_code_for_its_own_login() {
        use iced::advanced::{clipboard, mouse};
        use iced::runtime::{UserInterface, user_interface::Cache};

        let key = uuid::Uuid::from_u128(622);
        let login = Login {
            phase: LoginPhase::CallbackBlocked,
            ..Login::new(
                Provider::Codex,
                key,
                "/cagents-fixture/accounts/codex".into(),
            )
        };
        let mut renderer = crate::app::tests::headless_renderer();
        let mut ui = UserInterface::build(
            login_row(&login),
            iced::Size::new(1_100.0, 100.0),
            Cache::new(),
            &mut renderer,
        );
        ui.draw(
            &mut renderer,
            &cosmic::theme::active(),
            &iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let bounds = tree
            .root()
            .iter()
            .chain(tree.children())
            .find(|node| node.node().label() == Some("Use code"))
            .and_then(|node| node.node().bounds())
            .expect("the blocked row offers Use code");
        let point = iced::Point::new(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
                iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(matches!(
            messages.as_slice(),
            [Message::AccountUi(Action::UseCodeForBlockedLogin(login))] if *login == key
        ));
    }

    #[test]
    fn a_sign_in_waiting_to_be_asked_again_no_longer_points_at_its_terminal() {
        let mut login = Login {
            provider: Provider::Codex,
            key: uuid::Uuid::from_u128(1),
            home: "/cagents-fixture/accounts/codex/1".into(),
            phase: LoginPhase::Waiting,
            attempts: 0,
            next_check: 0,
            started_at: 0,
            recovered: false,
            after_busy: false,
            duplicate_of: None,
            refusal_noticed: false,
            discard_failures: 0,
            discard_cancelled_code: false,
        };
        assert!(login_caption(&login).starts_with("Finish signing in in the terminal"));
        // Between asks the phase is `Waiting` again, with the terminal ended.
        login.attempts = 1;
        assert_eq!(login_caption(&login), "Checking which account signed in…");
    }

    #[test]
    fn a_narrowing_card_drops_the_least_useful_columns_first() {
        let wide = layout(1_400.0);
        assert_eq!(wide.columns, Column::ORDER.to_vec());
        assert_eq!(wide.usage, USAGE_WIDTH);

        let mut previous = wide.columns.len();
        let mut dropped = Vec::new();
        for width in (300..1_400).rev().step_by(10) {
            let layout = layout(width as f32);
            assert!(layout.columns.len() <= previous, "{width}");
            previous = layout.columns.len();
            for column in Column::ORDER {
                if !layout.columns.contains(&column) && !dropped.contains(&column) {
                    dropped.push(column);
                }
            }
        }
        assert_eq!(dropped, Column::DROP_ORDER.to_vec());
        assert!(!wide.stacked && !wide.compact_toolbar);
        let narrow = layout(520.0);
        assert_eq!(narrow.columns, [Column::Session, Column::Weekly]);
        assert_eq!(narrow.usage, NARROW_USAGE_WIDTH);
        assert!(!narrow.stacked && narrow.compact_toolbar);
        // Never a row with no room for the account's name: its figures
        // move under it instead.
        let stacked = layout(360.0);
        assert_eq!(stacked.columns, [Column::Session, Column::Weekly]);
        assert!(stacked.stacked);
    }

    #[test]
    fn a_provider_that_reports_no_usage_has_one_usage_cell_in_line_with_the_rest() {
        let layout = layout(1_400.0);
        let claude = slots(&layout, Provider::Claude, 0);
        assert_eq!(
            claude,
            layout
                .columns
                .iter()
                .copied()
                .map(Slot::Column)
                .collect::<Vec<_>>()
        );
        let usage = Column::USAGE
            .iter()
            .map(|column| column.width(layout.usage))
            .sum::<f32>()
            + COLUMN_SPACING * (Column::USAGE.len() - 1) as f32;
        let total = |slots: &[Slot]| {
            slots.iter().map(|slot| slot.width(&layout)).sum::<f32>()
                + COLUMN_SPACING * slots.len() as f32
        };
        // Muse reports none; Antigravity, until its pools have figures.
        for provider in [Provider::Antigravity, Provider::Muse] {
            let joined = slots(&layout, provider, 0);
            assert_eq!(
                joined,
                [
                    Slot::Column(Column::Plan),
                    Slot::Usage { width: usage },
                    Slot::Column(Column::Status),
                    Slot::Column(Column::Updated),
                ],
                "{provider:?}"
            );
            // The same total width as Claude's cells, so Status and Updated
            // sit under the same titles in every group.
            assert_eq!(total(&joined), total(&claude), "{provider:?}");
        }
        // Antigravity's pools share that room, a cell each.
        let pooled = slots(&layout, Provider::Antigravity, 2);
        let share = (usage - COLUMN_SPACING) / 2.0;
        assert_eq!(
            pooled,
            [
                Slot::Column(Column::Plan),
                Slot::Pool {
                    index: 0,
                    width: share
                },
                Slot::Pool {
                    index: 1,
                    width: share
                },
                Slot::Column(Column::Status),
                Slot::Column(Column::Updated),
            ]
        );
        assert!((total(&pooled) - total(&claude)).abs() < 0.01);
        assert_eq!(
            pooled[1].title(&["Gemini Models", "Claude and GPT models"]),
            "Gemini Models"
        );
        // Muse's cell stays one cell whatever it is given.
        assert_eq!(slots(&layout, Provider::Muse, 2).len(), 4);
        // A pool too many for the room is left to the popover.
        let narrow = layout_of(520.0, &Column::ORDER);
        let fitted = slots(&narrow, Provider::Antigravity, 3);
        assert_eq!(
            fitted
                .iter()
                .filter(|slot| matches!(slot, Slot::Pool { .. }))
                .count(),
            2
        );
        assert!(
            fitted
                .iter()
                .all(|slot| slot.width(&narrow) >= NARROW_USAGE_WIDTH)
        );
        // With no usage column left there is no usage cell either.
        let bare = layout_of(1_400.0, &[Column::Plan, Column::Status]);
        assert_eq!(
            slots(&bare, Provider::Muse, 0),
            [Slot::Column(Column::Plan), Slot::Column(Column::Status)]
        );
        assert_eq!(
            slots(&bare, Provider::Antigravity, 2),
            [Slot::Column(Column::Plan), Slot::Column(Column::Status)]
        );
    }

    #[test]
    fn model_pools_take_the_session_and_weekly_columns_and_head_their_own() {
        let mut agy = account_with(Provider::Antigravity, 1, Some((0.86, 500)));
        let snapshot = agy.usage_for_test().snapshot.as_mut().unwrap();
        let pooled = |pool: &str, period: &str, used: f32| UsageWindow {
            key: format!("agy:{pool}:{period}"),
            kind: account::WindowKind::Scoped,
            label: format!("{pool} · {period}"),
            used,
            resets_at: None,
            span_secs: None,
            binding: false,
        };
        snapshot.windows = vec![
            pooled("Gemini Models", "5-hour", 0.35),
            pooled("Gemini Models", "Weekly", 0.19),
            pooled("Claude and GPT models", "5-hour", 0.86),
        ];
        snapshot.status = UsageStatus::Warning;
        let state = State {
            accounts: vec![agy],
            ..State::default()
        };
        assert_eq!(
            model_pools(&state, Provider::Antigravity),
            ["Gemini Models", "Claude and GPT models"]
        );
        // No "Model weekly" column of a pool's figures: they are the
        // pools' own, under their names.
        assert_eq!(
            shown_columns(&state, &[Provider::Antigravity]),
            [
                Column::Session,
                Column::Weekly,
                Column::Status,
                Column::Updated
            ]
        );
        // Where only one pool fits, it is the one running out.
        assert_eq!(
            tightest_pools(
                &state,
                Provider::Antigravity,
                model_pools(&state, Provider::Antigravity),
                1
            ),
            ["Claude and GPT models"]
        );
        let account = &state.accounts[0];
        // A warning from the other pool is not Gemini's.
        let gemini = &account.usage().snapshot.as_ref().unwrap().windows[0];
        assert_eq!(account.usage_tone(gemini, 1_000), ChipTone::Current);
        let tight = &account.usage().snapshot.as_ref().unwrap().windows[2];
        assert_eq!(account.usage_tone(tight, 1_000), ChipTone::Low);
    }

    #[test]
    fn columns_no_listed_account_reports_are_left_out() {
        let mut weekly = account_with(Provider::Claude, 1, Some((0.4, 500)));
        weekly.usage_for_test().snapshot.as_mut().unwrap().windows[0].kind =
            account::WindowKind::Weekly;
        let mut state = State {
            accounts: vec![weekly, account_with(Provider::Codex, 2, None)],
            ..State::default()
        };
        let providers = [Provider::Claude, Provider::Codex];
        // No plan, session, model window or extra usage anywhere, and no
        // status worth a column: one account's first check is yet to
        // answer. The fixtures' readings are old, which Updated says.
        assert_eq!(
            shown_columns(&state, &providers),
            [Column::Weekly, Column::Updated]
        );
        // One account starting a session window brings the column back for
        // every group.
        state
            .accounts
            .push(account_with(Provider::Codex, 3, Some((0.1, 900))));
        assert_eq!(
            shown_columns(&state, &providers),
            [Column::Session, Column::Weekly, Column::Updated]
        );
        // An account the pane does not list does not keep a column.
        state.accounts[2] = AccountState::new(Account::system(Provider::Codex));
        assert!(!shown_columns(&state, &providers).contains(&Column::Session));
    }

    #[test]
    fn an_antigravity_plan_badge_drops_the_name_its_heading_already_gives() {
        assert_eq!(short_plan(Provider::Antigravity, "Google AI Pro"), "Pro");
        assert_eq!(
            short_plan(Provider::Antigravity, "Google AI Ultra"),
            "Ultra"
        );
        assert_eq!(
            short_plan(Provider::Antigravity, "Google AI "),
            "Google AI "
        );
        assert_eq!(short_plan(Provider::Antigravity, "Free"), "Free");
        assert_eq!(
            short_plan(Provider::Claude, "Google AI Pro"),
            "Google AI Pro"
        );
    }

    fn account_with(provider: Provider, key: u128, left: Option<(f32, i64)>) -> AccountState {
        let account = if key == 0 {
            Account::system(provider)
        } else {
            Account::managed(
                provider,
                uuid::Uuid::from_u128(key),
                PathBuf::from(format!("/accounts/{key}")),
            )
        };
        let mut state = AccountState::new(account);
        state.usage_for_test().present = true;
        state.usage_for_test().snapshot = left.map(|(used, resets_at)| {
            let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", 1_000);
            snapshot.detail = None;
            snapshot.windows = vec![UsageWindow {
                key: "session".into(),
                kind: account::WindowKind::Session,
                label: "Session".into(),
                used,
                resets_at: Some(resets_at),
                span_secs: None,
                binding: false,
            }];
            snapshot
        });
        state
    }

    #[test]
    fn the_provider_filter_hides_other_groups_while_there_is_a_choice() {
        let mut state = State {
            accounts: vec![
                account_with(Provider::Claude, 1, None),
                account_with(Provider::Claude, 2, None),
                account_with(Provider::Codex, 3, None),
            ],
            ..State::default()
        };
        let every = providers_for_test(&state);
        assert!(every.contains(&Provider::Claude) && every.contains(&Provider::Codex));
        let counts = provider_counts(&state, &grouped_providers(&state));
        assert_eq!(counts, [(Provider::Claude, 2), (Provider::Codex, 1)]);
        state.table.filter = Some(Provider::Codex);
        assert_eq!(providers_for_test(&state), [Provider::Codex]);
        // A pick that lists nothing filters nothing, rather than leaving an
        // empty pane with no chip to undo it.
        state.table.filter = Some(Provider::Muse);
        assert_eq!(providers_for_test(&state), every);
        // Nor does a pick once its provider is the only one with accounts.
        state.table.filter = Some(Provider::Claude);
        state
            .accounts
            .retain(|account| account.account.provider == Provider::Claude);
        assert_eq!(
            providers_for_test(&state),
            grouped_providers(&state),
            "one provider's accounts leave no choice to filter by"
        );
        // The pick is kept, so a provider that briefly lists nothing (a
        // system account between checks) does not cost the reader it.
        assert_eq!(state.table.filter, Some(Provider::Claude));
        state.accounts.push(account_with(Provider::Codex, 3, None));
        assert_eq!(providers_for_test(&state), [Provider::Claude]);
    }

    #[test]
    fn rows_sort_by_headroom_reset_or_name_with_unknowns_last() {
        let state = State {
            accounts: vec![
                account_with(Provider::Claude, 0, None),
                account_with(Provider::Claude, 1, Some((0.9, 500))),
                account_with(Provider::Claude, 2, Some((0.2, 900))),
                account_with(Provider::Claude, 3, Some((0.5, 100))),
            ],
            // Before any window resets.
            now_ms: 1_000,
            ..State::default()
        };
        let keys = |sort| {
            rows(&state, Provider::Claude, sort)
                .iter()
                .map(|row| row.account.registry_key().map_or(0, |key| key.as_u128()))
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(Sort::Headroom), [2, 3, 1, 0]);
        assert_eq!(keys(Sort::Reset), [3, 1, 2, 0]);
        // Every managed account is "Claude account" until it is named or
        // its address is known; the system account is named for its CLI.
        assert_eq!(keys(Sort::Name)[0], 1);
        assert_eq!(*keys(Sort::Name).last().unwrap(), 0);
    }

    #[test]
    fn an_absent_system_account_is_not_listed_but_a_managed_one_always_is() {
        let mut state = State::default();
        let mut system = account_with(Provider::Codex, 0, None);
        system.usage_for_test().present = false;
        let mut managed = account_with(Provider::Codex, 7, None);
        managed.usage_for_test().present = false;
        state.accounts = vec![system, managed];
        let listed = rows(&state, Provider::Codex, Sort::Name);
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].account.is_system());
    }

    /// One short line: what failed, and while a check runs, that it does.
    /// The row's refresh control beside it is the way to try again, so the
    /// line does not name it.
    #[test]
    fn failure_caption_says_what_failed_in_one_short_line() {
        let now = 10 * schedule::MANUAL_DEBOUNCE;
        let mut account = AccountState::new(Account::system(Provider::Codex));
        account.usage_for_test().failure = Some("Codex could not read usage just now.".into());
        let caption = |account: &AccountState, at| failure_caption(account, at).unwrap();
        assert_eq!(
            caption(&account, now),
            "Check failed: Codex could not read usage just now"
        );
        account.schedule_for_test().start(Trigger::Manual, now);
        assert_eq!(
            caption(&account, now),
            "Check failed: Codex could not read usage just now · checking again…"
        );
        account.schedule_for_test().fail(now + 1);
        assert_eq!(
            caption(&account, now + schedule::MANUAL_DEBOUNCE),
            "Check failed: Codex could not read usage just now"
        );
    }

    #[test]
    fn failed_system_rows_keep_error_and_refresh_when_status_columns_drop() {
        use iced::advanced::{clipboard, mouse};
        use iced::runtime::{UserInterface, user_interface::Cache};

        let mut renderer = crate::app::tests::headless_renderer();
        for provider in [Provider::Claude, Provider::Codex] {
            let mut dropped_status = false;
            for width in [300.0, 380.0, 500.0, 1_200.0] {
                let mut app = crate::app::tests::context_inspector_test_app(false);
                app.account_ui.now_ms = 1_790_000_000_000;
                let now = app.account_ui.now_ms;
                let managed = app.account_ui.add_managed_fixture(provider, 1938006);
                app.account_ui
                    .set_fixture_label(&managed, Some("Other account"));
                app.account_ui
                    .registry
                    .set_default(&Account::system(provider));
                let completed = app.account_ui.account_mut(&managed).unwrap();
                // Synthetic completed-check timing keeps only the System row's
                // Refresh enabled; no provider future runs in this widget test.
                completed.schedule_for_test().start(Trigger::Manual, now);
                completed.schedule_for_test().succeed(now);
                assert!(!completed.schedule().in_flight(now));
                assert!(!completed.schedule().manual_ready(now));
                let id = Account::system(provider).id();
                let account = app.account_ui.account_mut(&id).unwrap();
                // A first failed check has no quota or reported identity. This
                // fixture exercises only the actual table's labels and input.
                account.usage_for_test().present = false;
                account.usage_for_test().snapshot = None;
                account.usage_for_test().identity = None;
                account.usage_for_test().failure =
                    Some("The provider returned no usable quota".into());

                let (_, columns) = table_layout(&app.account_ui, width);
                let status_visible = columns.columns.contains(&Column::Status);
                dropped_status |= !status_visible;
                assert_eq!(status_visible, width > 300.0, "{provider:?} {width}");
                let mut ui = UserInterface::build(
                    table(&app, width),
                    iced::Size::new(width, 600.0),
                    Cache::new(),
                    &mut renderer,
                );
                ui.draw(
                    &mut renderer,
                    &cosmic::theme::active(),
                    &iced::advanced::renderer::Style::default(),
                    mouse::Cursor::Unavailable,
                );
                let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
                let nodes = tree
                    .root()
                    .iter()
                    .chain(tree.children())
                    .collect::<Vec<_>>();
                let labels = nodes
                    .iter()
                    .filter_map(|node| node.node().label())
                    .collect::<Vec<_>>();
                let own = format!("{}'s own login", probe::cli_name(provider));
                assert!(labels.contains(&own.as_str()), "{provider:?} {width}");
                assert!(labels.contains(&"Other account"), "{provider:?} {width}");
                assert_eq!(
                    labels
                        .iter()
                        .copied()
                        .filter(|label| *label == "Default")
                        .count(),
                    1,
                    "{provider:?} {width}: both listed rows preserve the selected default"
                );
                // Every width explains the failure beneath the row, and the
                // row named for its login is not told so twice.
                assert!(
                    labels.contains(&"Check failed: The provider returned no usable quota"),
                    "{provider:?} {width}: {labels:?}"
                );
                assert_eq!(
                    labels
                        .iter()
                        .filter(|label| label.contains(own.as_str()))
                        .count(),
                    1,
                    "{provider:?} {width}: {labels:?}"
                );
                assert_eq!(
                    labels.contains(&"Check failed"),
                    status_visible,
                    "{provider:?} {width}: the status column names the failed check"
                );
                let refresh = nodes
                    .iter()
                    .filter(|node| node.node().label() == Some("Check now"))
                    .collect::<Vec<_>>();
                assert_eq!(refresh.len(), 1, "{provider:?} {width}");
                assert!(!refresh[0].node().is_disabled());
                let bounds = refresh[0].node().bounds().expect("refresh geometry");
                let refresh = iced::Rectangle {
                    x: bounds.x0 as f32,
                    y: bounds.y0 as f32,
                    width: (bounds.x1 - bounds.x0) as f32,
                    height: (bounds.y1 - bounds.y0) as f32,
                };
                assert_eq!(refresh.width, design::COMPACT_CONTROL_SIZE);
                assert_eq!(refresh.height, design::COMPACT_CONTROL_SIZE);
                assert!(
                    refresh.x.is_finite()
                        && refresh.y.is_finite()
                        && refresh.x >= 0.0
                        && refresh.x + refresh.width <= width
                        && refresh.y >= 0.0
                        && refresh.y + refresh.height <= 600.0,
                    "{provider:?} {width}: full retry target stays inside the pane"
                );
                let point = refresh.center();
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[
                        iced::Event::Mouse(mouse::Event::CursorMoved { position: point }),
                        iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    ],
                    mouse::Cursor::Available(point),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                assert!(
                    matches!(messages.as_slice(), [Message::AccountUi(Action::Refresh(actual))] if actual == &id),
                    "{provider:?} {width}: actual retry click keeps the original account"
                );
            }
            assert!(
                dropped_status,
                "{provider:?}: a width drops the Status column"
            );
        }
    }

    #[test]
    fn escape_closes_a_menu_before_a_rename() {
        let id = Account::system(Provider::Claude).id();
        let mut table = Table {
            menu: Some(id.clone()),
            rename: Some((id.clone(), "Work".into())),
            ..Table::default()
        };
        table.escape();
        assert_eq!(table.menu, None);
        assert!(table.rename.is_some());
        table.escape();
        assert_eq!(table.rename, None);
        assert!(!table.has_popup());
    }

    #[test]
    fn evidence_account_label_and_rename_field_hide_complete_mailboxes() {
        use iced::{
            Size,
            advanced::{mouse, renderer::Style},
            runtime::{UserInterface, user_interface::Cache},
        };

        let mut renderer = crate::app::tests::headless_renderer();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.account_ui.alias_addresses_for_test();
        let id = Account::system(Provider::Codex).id();
        for (mailbox, redact) in [
            (r#""Sample @ work"@example.com"#, true),
            ("$sample@example.com", true),
            (r#""Sample @ work"@example.test"#, false),
        ] {
            let label = format!("Work <{mailbox}>");
            app.account_ui.set_fixture_label(&id, Some(&label));
            let alias = app.account_ui.display_address(mailbox);
            let expected_label = format!("Work <{alias}>");
            for renaming in [false, true] {
                app.account_ui.table.rename = renaming.then(|| (id.clone(), label.clone()));
                let account = app.account_ui.account(&id).unwrap();
                let mut ui = UserInterface::build(
                    account_cell(&app, account, None, None, None),
                    Size::new(500.0, 200.0),
                    Cache::new(),
                    &mut renderer,
                );
                ui.draw(
                    &mut renderer,
                    &cosmic::theme::active(),
                    &Style::default(),
                    mouse::Cursor::Unavailable,
                );
                let accessible = ui.a11y_nodes(mouse::Cursor::Unavailable);
                let entry = accessible
                    .root()
                    .iter()
                    .chain(accessible.children())
                    .map(|node| node.node())
                    .find(|node| node.label() == Some(expected_label.as_str()))
                    .expect("the account label uses the identity alias");
                let expected_value = if redact {
                    "•".repeat(label.chars().count())
                } else {
                    label.clone()
                };
                assert_eq!(entry.value(), renaming.then_some(expected_value.as_str()));
            }
        }
    }

    #[test]
    fn a_failed_check_keeps_usage_and_explains_it_in_wide_and_narrow_rows() {
        use iced::advanced::{
            Layout as WidgetLayout, layout,
            widget::{Operation, Tree},
        };

        #[derive(Default)]
        struct Texts(Vec<(String, iced::Rectangle)>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
                self.0.push((text.to_owned(), bounds));
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let measure = |app: &Cagents, id: &AccountId, width: f32| {
            let mut element = row(
                app,
                app.account_ui.account(id).unwrap(),
                &layout(width),
                &[],
                None,
                None,
                None,
            );
            let mut tree = Tree::new(element.as_widget());
            let available = width.min(MAX_WIDTH) - 2.0 * GUTTER;
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(iced::Size::ZERO, iced::Size::new(available, 900.0)),
            );
            let mut texts = Texts::default();
            element.as_widget_mut().operate(
                &mut tree,
                WidgetLayout::new(&node),
                &renderer,
                &mut texts,
            );
            (texts.0, node.size(), node.children()[0].bounds())
        };
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Codex, 1167);
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", app.account_ui.now_ms);
        snapshot.detail = None;
        snapshot.windows = vec![UsageWindow {
            key: "session".into(),
            kind: account::WindowKind::Session,
            label: "Session".into(),
            used: 0.4,
            resets_at: None,
            span_secs: None,
            binding: false,
        }];
        // Exercise accepted probe completions; no returned background Task is polled.
        let probe = |app: &mut crate::app::Cagents, id: &AccountId, outcome| {
            let now = app.account_ui.now_ms;
            let ticket = app.account_ui.begin_probe_for_test(id, Trigger::Focus, now);
            drop(app.update(Message::AccountUi(Action::ProbeFinished(
                ticket.answered(outcome, false),
            ))));
        };
        probe(
            &mut app,
            &id,
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(snapshot.clone()),
            },
        );
        let widths = [1_400.0, 1_100.0, 520.0, 360.0];
        for mode in AccountUsageDisplay::ALL {
            app.settings.account_usage_display = mode;
            for width in widths {
                let (texts, _, _) = measure(&app, &id, width);
                let (expected, opposite) = match mode {
                    AccountUsageDisplay::Left => ("60% left", "40% used"),
                    AccountUsageDisplay::Used => ("40% used", "60% left"),
                };
                assert!(texts.iter().any(|(text, _)| text == expected));
                assert!(!texts.iter().any(|(text, _)| text == opposite));
            }
        }
        app.settings.account_usage_display = AccountUsageDisplay::Left;
        let healthy = widths.map(|width| measure(&app, &id, width));
        // A healthy account, checked lately, is the usual case: no badge
        // says so.
        assert!(healthy.iter().all(|(texts, _, _)| {
            texts.iter().any(|(text, _)| text == "60% left")
                && !texts.iter().any(|(text, _)| text == "Available")
                && !texts
                    .iter()
                    .any(|(text, _)| text.starts_with("Check failed:"))
        }));
        let failure = "Codex did not answer within 30 seconds";
        probe(&mut app, &id, Outcome::Failed(failure.into()));
        assert_eq!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .as_ref(),
            Some(&snapshot)
        );
        let caption =
            "Check failed: Codex did not answer within 30 seconds · showing the last figures";
        let mut wide_caption_height = None;
        for (index, width) in widths.into_iter().enumerate() {
            let (texts, size, controls) = measure(&app, &id, width);
            assert_eq!(
                controls, healthy[index].2,
                "existing controls stay in child zero"
            );
            assert!(texts.iter().any(|(text, _)| text == "60% left"));
            assert!(!texts.iter().any(|(text, _)| text == "Available"));
            assert_eq!(
                texts.iter().any(|(text, _)| text == "Check failed"),
                layout(width).columns.contains(&Column::Status),
            );
            let matches = texts
                .iter()
                .filter(|(text, _)| text == caption)
                .collect::<Vec<_>>();
            assert_eq!(
                matches.len(),
                1,
                "reason must be rendered, not tooltip-only: {width}"
            );
            let bounds = matches[0].1;
            assert!(bounds.width.is_finite() && bounds.height.is_finite());
            assert!(bounds.width > 0.0 && bounds.height > 0.0);
            assert!(bounds.y >= controls.y + controls.height);
            assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= size.width + 0.1);
            assert!(bounds.y + bounds.height <= size.height + 0.1);
            assert!(size.height > healthy[index].1.height);
            if index == 0 {
                wide_caption_height = Some(bounds.height);
            }
            if width == 360.0 {
                assert!(
                    bounds.height > wide_caption_height.unwrap(),
                    "narrow reason wraps"
                );
                assert!(!layout(width).columns.contains(&Column::Status));
            }
        }
        probe(
            &mut app,
            &id,
            Outcome::Answered {
                identity: None,
                catalog: None,
                snapshot: Box::new(snapshot.clone()),
            },
        );
        assert_eq!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .as_ref(),
            Some(&snapshot)
        );
        for (index, width) in widths.into_iter().enumerate() {
            let (texts, size, controls) = measure(&app, &id, width);
            assert_eq!((size, controls), (healthy[index].1, healthy[index].2));
            assert!(texts.iter().any(|(text, _)| text == "60% left"));
            assert!(
                !texts
                    .iter()
                    .any(|(text, _)| text.starts_with("Check failed:"))
            );
            assert!(!texts.iter().any(|(text, _)| text == "Check failed"));
            assert!(!texts.iter().any(|(text, _)| text == "Available"));
        }
        // Long transport diagnostics cannot turn the visible row into an
        // unbounded body. Unicode stays intact, and what the figures are is
        // outside the cap.
        let long_failure = "界🙂é ".repeat(4_000);
        probe(&mut app, &id, Outcome::Failed(long_failure.clone()));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(state.usage().failure.as_ref(), Some(&long_failure));
        assert_eq!(state.usage().snapshot.as_ref(), Some(&snapshot));
        // status_badge's existing tooltip still formats this whole state.usage().failure.
        let expected = format!(
            "Check failed: {}… · showing the last figures",
            "界🙂é ".repeat(30).trim_end(),
        );
        let (texts, size, controls) = measure(&app, &id, 360.0);
        let captions = texts
            .iter()
            .filter(|(text, _)| text.starts_with("Check failed:"))
            .collect::<Vec<_>>();
        assert_eq!(captions.len(), 1);
        assert_eq!(captions[0].0, expected);
        assert!(captions[0].0.chars().count() < 180);
        assert!(captions[0].1.height.is_finite() && captions[0].1.height > 0.0);
        assert!(captions[0].1.x + captions[0].1.width <= size.width + 0.1);
        assert!(captions[0].1.y + captions[0].1.height <= size.height + 0.1);
        assert_eq!(controls, healthy[3].2);
        // Existing sentence punctuation is not duplicated by the caption.
        probe(
            &mut app,
            &id,
            Outcome::Failed("Codex could not read usage just now.".into()),
        );
        let (texts, _, _) = measure(&app, &id, 520.0);
        assert!(texts.iter().any(|(text, _)| text
            == "Check failed: Codex could not read usage just now · showing the last figures"));
        // A first failed check explains the failure without claiming cached figures.
        let unchecked = app.account_ui.add_managed_fixture(Provider::Codex, 1168);
        probe(&mut app, &unchecked, Outcome::Failed(failure.into()));
        let (texts, _, _) = measure(&app, &unchecked, 360.0);
        assert!(
            texts
                .iter()
                .any(|(text, _)| text == "Check failed: Codex did not answer within 30 seconds")
        );
        assert!(!texts.iter().any(|(text, _)| text.contains("last figures")));
    }

    fn rendered_texts(mut element: Element<'_, Message>, width: f32) -> Vec<String> {
        use iced::advanced::{
            Layout as WidgetLayout, layout,
            widget::{Operation, Tree},
        };

        #[derive(Default)]
        struct Texts(Vec<String>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
                self.0.push(text.to_owned());
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 900.0)),
        );
        let mut texts = Texts::default();
        element
            .as_widget_mut()
            .operate(&mut tree, WidgetLayout::new(&node), &renderer, &mut texts);
        texts.0
    }

    /// What a row reads, laid out at `width`: each text it draws.
    fn row_texts(app: &Cagents, id: &AccountId, width: f32) -> Vec<String> {
        let state = &app.account_ui;
        let account = state.account(id).unwrap();
        let pools = model_pools(state, account.account.provider);
        let layout = layout_of(width, &shown_columns(state, &[account.account.provider]));
        let element = widget::column::with_children(vec![
            column_titles(&layout, account.account.provider, &pools),
            row(app, account, &layout, &pools, None, None, None),
        ])
        .into();
        rendered_texts(element, width.min(MAX_WIDTH) - 2.0 * GUTTER)
    }

    /// The pane's header reads as Settings' does: a page title, then only
    /// what the reader needs to know. A project that chose an account says
    /// which; how to choose one is left to the account's menu (#5551).
    #[test]
    fn the_header_names_the_accounts_a_project_uses_and_nothing_else() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 201);
        let project = (
            crate::model::ProjectId::new(),
            "Fixture",
            Path::new("/fixture"),
        );
        let header = |app: &Cagents| {
            let state = &app.account_ui;
            let (providers, layout) = table_layout(state, 900.0);
            rendered_texts(
                toolbar(state, &layout, false, &providers, &[], Some(project)),
                900.0 - 2.0 * GUTTER,
            )
        };
        let texts = header(&app);
        assert_eq!(
            texts.first().map(String::as_str),
            Some("Accounts"),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("Fixture")
                || text.contains("Compare usage")
                || text.contains("Use for this project")),
            "{texts:?}"
        );

        let account = app.account_ui.account(&id).unwrap();
        let name = app.account_ui.display_name(account);
        let mut registry = app.account_ui.registry.clone();
        registry.set_project_default(Path::new("/fixture"), &account.account);
        app.account_ui.set_registry(registry);
        let texts = header(&app);
        assert!(
            texts
                .iter()
                .any(|text| *text
                    == format!("Fixture uses {name} for {}.", Provider::Claude.label())),
            "{texts:?}"
        );
    }

    #[test]
    fn default_account_menus_describe_shell_binding_only_when_supported() {
        let project = (
            crate::model::ProjectId::new(),
            "Fixture",
            Path::new("/fixture"),
        );
        for (provider, expected) in [
            (
                Provider::Claude,
                [
                    "New conversations and shell terminals use this account",
                    "New shells and conversations in every worktree of this project use this account",
                ],
            ),
            (
                Provider::Antigravity,
                [
                    "New conversations use this account",
                    "New conversations in every worktree of this project use this account",
                ],
            ),
        ] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let id = app.account_ui.add_managed_fixture(provider, 201);
            let account = app.account_ui.account(&id).unwrap();
            let texts = rendered_texts(menu(&app, account, Some(project)), 320.0);
            assert!(
                expected
                    .iter()
                    .all(|label| texts.iter().any(|text| text == *label)),
                "{texts:?}"
            );
        }
    }

    #[test]
    fn an_antigravity_row_shows_each_model_pool_or_why_it_has_none() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let id = app
            .account_ui
            .add_managed_fixture(Provider::Antigravity, 3906);
        let now = app.account_ui.now_ms;
        let now_seconds = unix_seconds(now);
        let pooled = |pool: &str, period: &str, used: f32, reset_in: i64| UsageWindow {
            key: format!("agy:{pool}:{period}"),
            kind: account::WindowKind::Scoped,
            label: format!("{pool} · {period}"),
            used,
            resets_at: Some(now_seconds + reset_in),
            span_secs: None,
            binding: false,
        };
        let answer = |app: &mut crate::app::Cagents, snapshot: UsageSnapshot| {
            let now = app.account_ui.now_ms;
            let ticket = app
                .account_ui
                .begin_probe_for_test(&id, Trigger::Focus, now);
            drop(
                app.update(Message::AccountUi(Action::ProbeFinished(ticket.answered(
                    Outcome::Answered {
                        identity: None,
                        catalog: None,
                        snapshot: Box::new(snapshot),
                    },
                    false,
                )))),
            );
        };
        let mut snapshot = UsageSnapshot::state(UsageStatus::Warning, "", now);
        snapshot.detail = None;
        snapshot.windows = vec![
            pooled("Gemini Models", "5-hour", 0.35, 2 * 3600),
            pooled("Gemini Models", "Weekly", 0.19, 4 * 86_400),
            pooled("Claude and GPT models", "5-hour", 0.86, 3 * 3600),
            pooled("Claude and GPT models", "Weekly", 0.58, 5 * 86_400),
        ];
        answer(&mut app, snapshot);
        for width in [1_400.0, 520.0, 360.0] {
            let texts = row_texts(&app, &id, width);
            // Each pool under its own name, at the window it has least of.
            for text in [
                "Gemini Models",
                "Claude and GPT models",
                "65% left",
                "14% left",
            ] {
                assert!(
                    texts.iter().any(|shown| shown == text),
                    "{width}: {texts:?}"
                );
            }
            assert!(
                !texts
                    .iter()
                    .any(|shown| shown == "Not reported" || shown == "Model weekly"),
                "{width}: {texts:?}"
            );
        }

        let reason = "Antigravity took too long to report its usage limits.";
        answer(
            &mut app,
            UsageSnapshot::state(UsageStatus::Ok, reason, now + 1),
        );
        for width in [1_400.0, 520.0, 360.0] {
            let texts = row_texts(&app, &id, width);
            assert!(
                texts.iter().any(|shown| shown == reason),
                "{width}: {texts:?}"
            );
        }
        // Signed in all the same, so it can still be used: nothing marks it
        // as anything but the usual.
        let wide = row_texts(&app, &id, 1_400.0);
        assert!(
            !wide
                .iter()
                .any(|shown| shown == "Signed out" || shown == "Check failed"),
            "{wide:?}"
        );
        // With no figures anywhere there are no usage columns: the line
        // beneath says why.
        assert!(!wide.iter().any(|shown| shown == "Usage"), "{wide:?}");
    }

    #[test]
    fn a_missing_cli_is_explained_once_for_the_group_with_its_remedy() {
        use iced::advanced::{
            Layout as WidgetLayout, layout,
            widget::{Operation, Tree},
        };

        #[derive(Default)]
        struct Texts(Vec<String>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
                self.0.push(text.to_owned());
            }
        }
        let renderer = crate::app::tests::headless_renderer();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let first = app.account_ui.add_managed_fixture(Provider::Codex, 1168);
        let second = app.account_ui.add_managed_fixture(Provider::Codex, 1169);
        app.account_ui.installed.insert(Provider::Codex, false);
        for id in [&first, &second] {
            app.account_ui
                .account_mut(id)
                .unwrap()
                .usage_for_test()
                .failure = Some("Codex is not installed".into());
        }
        let width = 1_100.0;
        let mut element = group(&app, Provider::Codex, &layout(width), None);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 2_000.0)),
        );
        let mut texts = Texts::default();
        element
            .as_widget_mut()
            .operate(&mut tree, WidgetLayout::new(&node), &renderer, &mut texts);
        let texts = texts.0;
        let count = |wanted: &str| texts.iter().filter(|text| text.as_str() == wanted).count();
        assert_eq!(
            count("Codex CLI not found on PATH. Install it, then refresh Accounts."),
            1
        );
        assert_eq!(count("Install Codex"), 1);
        assert!(
            !texts
                .iter()
                .any(|text| text.starts_with("Last check failed:")),
            "rows do not repeat the group's explanation: {texts:?}"
        );
    }

    /// A window with a linked Codex home, whose menu can offer to forget it,
    /// and the directory holding the home.
    pub(in crate::app) fn linked_home(app: &mut Cagents) -> (AccountId, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("linked");
        std::fs::create_dir(&home).unwrap();
        let key = uuid::Uuid::new_v4();
        let mut registry = app.account_ui.registry.clone();
        registry
            .link(
                Provider::Codex,
                key,
                home.clone(),
                None,
                app.account_ui.homes.as_ref(),
                1,
            )
            .unwrap();
        app.account_ui.set_registry(registry);
        (Account::linked(Provider::Codex, key, home).id(), directory)
    }

    /// The menu of the account asked about forgetting, while one is.
    pub(in crate::app) fn asking_menu(app: &Cagents) -> Option<Element<'_, Message>> {
        let id = app.account_ui.table.confirm_remove.as_ref()?;
        Some(menu(app, app.account_ui.account(id)?, None))
    }

    /// The account whose menu is open, asking or not.
    pub(in crate::app) fn menu_account(app: &Cagents) -> Option<AccountId> {
        app.account_ui.table.menu.clone()
    }

    /// The account menu that is open, asking or not.
    pub(in crate::app) fn open_menu(app: &Cagents) -> Option<Element<'_, Message>> {
        let id = app.account_ui.table.menu.as_ref()?;
        Some(menu(app, app.account_ui.account(id)?, None))
    }

    /// Escape in an open account menu, as the window delivers it: first to
    /// the menu's surface, whose messages are handled before the window's
    /// key subscription hears the same key, captured. `focus` focuses the
    /// rendered control with that id first.
    fn escape_through_the_menu(app: &mut Cagents, account: &AccountId, focus: Option<widget::Id>) {
        use iced::advanced::{clipboard, widget::operation};
        use iced::runtime::{UserInterface, user_interface::Cache};
        use iced::{Event, Point, Size, mouse};

        let mut renderer = crate::app::tests::headless_renderer();
        let messages = {
            let state = app.account_ui.account(account).unwrap();
            let element = actions(app, state, app.account_ui.now_ms, None);
            let mut ui = UserInterface::build(
                element,
                Size::new(700.0, 600.0),
                Cache::new(),
                &mut renderer,
            );
            if let Some(focus) = focus {
                ui.operate(&renderer, &mut operation::focusable::focus(focus));
            }
            let mut messages = Vec::new();
            let _ = ui.update(
                &[Event::Keyboard(crate::app::dialog_ui::tests::key_press(
                    keyboard::key::Named::Escape,
                ))],
                mouse::Cursor::Available(Point::new(690.0, 590.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            messages
        };
        assert!(!messages.is_empty(), "the menu's surface answers Escape");
        for message in messages {
            drop(app.update(message));
        }
        drop(app.update(Message::KeyEvent {
            event: crate::app::dialog_ui::tests::key_press(keyboard::key::Named::Escape),
            captured: true,
        }));
    }

    /// One Escape answers one thing. In a menu asking whether to forget a
    /// home, it withdraws the question and leaves the menu open; in a menu
    /// open over a rename, it closes the menu and leaves the rename.
    #[test]
    fn one_escape_in_an_account_menu_answers_only_the_innermost_thing() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (account, _home) = linked_home(&mut app);
        drop(app.update(Message::AccountUi(Action::Menu(Some(account.clone())))));
        drop(app.update(Message::AccountUi(Action::Remove(account.clone()))));
        assert!(app.account_forget_asked());
        escape_through_the_menu(&mut app, &account, Some(forget_cancel_id(&account)));
        assert!(!app.account_forget_asked(), "the question is withdrawn");
        assert_eq!(
            app.account_ui.table.menu.as_ref(),
            Some(&account),
            "its menu stays open"
        );

        app.account_ui.table.rename = Some((account.clone(), "Work".into()));
        escape_through_the_menu(&mut app, &account, None);
        assert_eq!(app.account_ui.table.menu, None, "the menu closes");
        assert!(
            app.account_ui.table.rename.is_some(),
            "and the rename beneath it carries on"
        );
        assert!(!app.escape_answered, "the key is spent once");
    }

    #[test]
    fn removal_menus_keep_managed_files_and_only_allow_linked_forget() {
        use iced::advanced::{clipboard, widget::Operation};
        use iced::runtime::{UserInterface, user_interface::Cache};
        use iced::{Event, Point, Rectangle, Size, mouse};

        #[derive(Default)]
        struct Texts(Vec<(String, Rectangle)>);
        impl Operation for Texts {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text(&mut self, _: Option<&widget::Id>, bounds: Rectangle, text: &str) {
                self.0.push((text.into(), bounds));
            }
        }
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let managed = app.account_ui.add_managed_fixture(Provider::Codex, 1087);
        let directory = tempfile::tempdir().unwrap();
        let linked_home = directory.path().join("linked");
        std::fs::create_dir(&linked_home).unwrap();
        let linked_key = uuid::Uuid::new_v4();
        let mut registry = app.account_ui.registry.clone();
        registry
            .link(
                Provider::Codex,
                linked_key,
                linked_home.clone(),
                None,
                app.account_ui.homes.as_ref(),
                1,
            )
            .unwrap();
        app.account_ui.set_registry(registry);
        let linked = Account::linked(Provider::Codex, linked_key, linked_home).id();
        let mut renderer = crate::app::tests::headless_renderer();
        for width in [700.0, 320.0] {
            for (id, enabled) in [(managed.clone(), false), (linked.clone(), true)] {
                app.account_ui.table.confirm_remove = Some(id.clone());
                app.account_ui.table.confirm_in_use = 1;
                let account = app.account_ui.account(&id).unwrap();
                let element = menu(&app, account, None);
                let mut ui = UserInterface::build(
                    element,
                    Size::new(width, 600.0),
                    Cache::new(),
                    &mut renderer,
                );
                let mut texts = Texts::default();
                ui.operate(&renderer, &mut texts);
                let button = if enabled {
                    "Forget home"
                } else {
                    "Removal unavailable"
                };
                assert!(!texts.0.iter().any(|(text, _)| text.contains("Resuming saved conversations will require")));
                let caption = if enabled {
                    "This only removes the home from cagents. Its login, sessions and files stay where they are."
                } else {
                    "Managed accounts can't be removed yet. This one stays, with its login, conversations and files unchanged."
                };
                let bounds = texts
                    .0
                    .iter()
                    .find(|(text, _)| text == caption)
                    .expect("visible truthful caption")
                    .1;
                assert!(bounds.width > 0.0 && bounds.height > 0.0 && bounds.height.is_finite());
                assert!(bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.1);
                assert!(bounds.y + bounds.height < 600.0);
                let target = texts
                    .0
                    .iter()
                    .find(|(text, _)| text == button)
                    .expect("button label")
                    .1;
                let point = Point::new(target.center_x(), target.center_y());
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[
                        Event::Mouse(mouse::Event::CursorMoved { position: point }),
                        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    ],
                    mouse::Cursor::Available(point),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                if enabled {
                    assert!(
                        matches!(messages.as_slice(), [Message::AccountUi(Action::RemoveConfirm(received))] if *received == id)
                    );
                } else {
                    assert!(
                        messages.is_empty(),
                        "managed removal has no native callback"
                    );
                }
            }
        }
    }
    #[test]
    fn reported_plan_badges_stay_inside_their_columns_without_covering_usage_or_actions() {
        use iced::advanced::{Renderer as _, clipboard, mouse, renderer, renderer::Headless as _};
        use iced::runtime::{UserInterface, user_interface::Cache};
        use iced::{Color, Event, Point, Rectangle, Size};

        struct Rendered {
            pixels: Vec<u8>,
            plan: Option<Rectangle>,
            session: Rectangle,
        }
        let mut renderer = crate::app::tests::headless_renderer();
        let mut render = |reported: &str, width: f32| {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let now = 1_790_000_000_000;
            app.account_ui.now_ms = now;
            let id = Account::system(Provider::Claude).id();
            let account = app.account_ui.account_mut(&id).unwrap();
            account.usage_for_test().present = true;
            let mut snapshot = UsageSnapshot::state(UsageStatus::Warning, "", now);
            snapshot.plan = Some("max".into());
            snapshot.plan_display_name = Some(reported.into());
            snapshot.rate_limit_tier = Some("fixture-rate-tier_999x".into());
            snapshot.windows = vec![UsageWindow {
                key: "session".into(),
                kind: account::WindowKind::Session,
                label: "Session".into(),
                used: 0.82,
                resets_at: None,
                span_secs: None,
                binding: false,
            }];
            account.usage_for_test().snapshot = Some(snapshot);
            assert_eq!(
                account.plan().as_deref(),
                Some(reported),
                "reported casing and punctuation are not reformatted"
            );
            let full_plan =
                format!("Plan: {reported}\nReported rate-limit tier: fixture-rate-tier_999x");
            let size = Size::new(width, 600.0);
            let viewport = Rectangle::with_size(size);
            let mut ui =
                UserInterface::build(table(&app, width), size, Cache::new(), &mut renderer);
            renderer.reset(viewport);
            ui.draw(
                &mut renderer,
                &cosmic::theme::active(),
                &renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
            let pixels = renderer.screenshot(Size::new(width as u32, 600), 1.0, Color::BLACK);
            let accessible = ui.a11y_nodes(mouse::Cursor::Unavailable);
            let nodes = accessible
                .root()
                .iter()
                .chain(accessible.children())
                .collect::<Vec<_>>();
            let bounds = |label: &str| {
                nodes
                    .iter()
                    .find(|node| node.node().label() == Some(label))
                    .map(|node| {
                        let bounds = node.node().bounds().expect("named table cell geometry");
                        Rectangle::new(
                            Point::new(bounds.x0 as f32, bounds.y0 as f32),
                            Size::new(
                                (bounds.x1 - bounds.x0) as f32,
                                (bounds.y1 - bounds.y0) as f32,
                            ),
                        )
                    })
            };
            // The accessible label retains the entire reported name even
            // when native text shaping shortens what fits in this cell.
            let plan = bounds(&full_plan);
            assert_eq!(
                plan.is_some(),
                table_layout(&app.account_ui, width)
                    .1
                    .columns
                    .contains(&Column::Plan)
            );
            let session = bounds("18% left").expect("session usage remains readable");
            if let Some(plan) = plan {
                assert!(plan.width > 0.0 && plan.width <= Column::Plan.width(USAGE_WIDTH) + 0.01);
                assert!(
                    plan.x + plan.width <= session.x,
                    "plan cannot overlap session text"
                );
            }
            for (label, expected) in [("Check now", true), ("Account actions", false)] {
                let target = bounds(label).expect("essential action remains accessible");
                assert_eq!(target.width, design::COMPACT_CONTROL_SIZE);
                assert_eq!(target.height, design::COMPACT_CONTROL_SIZE);
                if target.y < session.y + session.height && session.y < target.y + target.height {
                    assert!(target.x >= session.x + session.width);
                }
                assert!(
                    target.x + target.width <= width && target.y + target.height <= size.height
                );
                let point = target.center();
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[
                        Event::Mouse(mouse::Event::CursorMoved { position: point }),
                        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    ],
                    mouse::Cursor::Available(point),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut messages,
                );
                if expected {
                    assert!(
                        matches!(messages.as_slice(), [Message::AccountUi(Action::Refresh(account))] if account == &id)
                    );
                } else {
                    assert!(
                        matches!(messages.as_slice(), [Message::AccountUi(Action::Menu(Some(account)))] if account == &id)
                    );
                }
            }
            Rendered {
                pixels,
                plan,
                session,
            }
        };
        for width in [360.0, 520.0, 800.0, 920.0, 1_200.0] {
            let baseline = render("Ultra", width);
            for reported in [
                "Max 5x",
                "Max 20x",
                "Ultra",
                "Fixture Horizon",
                "mAX / EDU · Preview!",
                "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
            ] {
                let actual = render(reported, width);
                assert_eq!(
                    actual.session, baseline.session,
                    "reported plan must not shift usage at {width}"
                );
                let allowed = actual.plan.map(|bounds| {
                    (
                        bounds.x.floor() as usize,
                        (bounds.x + Column::Plan.width(USAGE_WIDTH)).ceil() as usize,
                    )
                });
                for (index, (actual, before)) in actual
                    .pixels
                    .chunks_exact(4)
                    .zip(baseline.pixels.chunks_exact(4))
                    .enumerate()
                {
                    if actual != before {
                        let x = index % width as usize;
                        assert!(
                            allowed.is_some_and(|(left, right)| x >= left && x < right),
                            "plan {reported:?} painted outside its actual column at x={x}, width={width}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_lasts_column_is_left_out_when_every_verdict_is_a_dash() {
        use cagents_ui_accounts::forecast::Pace;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let now = 1_790_000_000_000;
        app.account_ui.now_ms = now;
        let id = Account::system(Provider::Claude).id();
        let account = app.account_ui.account_mut(&id).unwrap();
        account.usage_for_test().present = true;
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        snapshot.windows = vec![UsageWindow {
            key: "weekly".into(),
            kind: account::WindowKind::Weekly,
            label: "Weekly".into(),
            used: 0.4,
            resets_at: Some(unix_seconds(now) + 86_400),
            span_secs: None,
            binding: false,
        }];
        account.usage_for_test().snapshot = Some(snapshot);
        let with = |verdict| {
            let mut forecasts = forecast::Forecasts::default();
            forecasts.accounts.insert(
                id.clone(),
                forecast::AccountForecast {
                    weekly: Some(WindowForecast {
                        kind: account::WindowKind::Weekly,
                        left: 0.6,
                        observed_at: unix_seconds(now) as u64,
                        resets_at: Some(unix_seconds(now) as u64 + 86_400),
                        period: 7 * 86_400,
                        pace: Pace::Rough(1e-7),
                        verdict,
                    }),
                    session: None,
                    chart: None,
                },
            );
            Arc::new(forecasts)
        };
        let shows_lasts = |app: &Cagents| {
            table_layout(&app.account_ui, 1_400.0)
                .1
                .columns
                .contains(&Column::Lasts)
        };
        app.account_ui.forecasts = with(Verdict::Stale);
        assert!(!shows_lasts(&app), "an old reading's dash is no column");
        app.account_ui.forecasts = with(Verdict::LastsUntilReset {
            resets_at: Some(unix_seconds(now) as u64 + 86_400),
        });
        assert!(shows_lasts(&app));
    }

    /// The advice tags an account's row only while cagents chooses one, and
    /// a provider with no weekly pool still shows it.
    #[test]
    fn the_most_to_spare_advice_shows_only_while_cagents_chooses_the_account() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 301);
        let mut forecasts = forecast::Forecasts::default();
        forecasts.next_up.insert(
            Provider::Claude,
            forecast::NextUp {
                account: id.clone(),
                remaining_basis_points: 6_000,
                window_remaining_basis_points: 4_300,
                window: crate::account::routing::ScoredWindow::Session,
            },
        );
        app.account_ui.forecasts = Arc::new(forecasts);
        let texts = |app: &Cagents| {
            let (_, layout) = table_layout(&app.account_ui, 1_400.0);
            rendered_texts(
                group(app, Provider::Claude, &layout, None),
                1_400.0 - 2.0 * GUTTER,
            )
        };
        let account = app.account_ui.account(&id).unwrap();
        let shown = texts(&app);
        assert!(shown.contains(&"Most to spare".to_owned()), "{shown:?}");
        // Its reason is the tag's tooltip, not a paragraph on the card.
        assert!(
            !shown
                .iter()
                .any(|text| text.contains("of its session to go")),
            "{shown:?}"
        );

        // Nor is an account archived since the forecast named it.
        let mut archived = app.account_ui.registry.clone();
        let key = account.account.registry_key().unwrap();
        assert!(archived.archive_duplicate(key, &Account::system(Provider::Claude)));
        let kept = std::mem::replace(&mut app.account_ui.registry, archived);
        assert!(app.most_to_spare(Provider::Claude).is_none());
        app.account_ui.registry = kept;
        let account = app.account_ui.account(&id).unwrap();

        // Choosing a default account leaves nothing to advise on.
        let mut registry = app.account_ui.registry.clone();
        registry.set_default(&account.account);
        app.account_ui.set_registry(registry);
        assert!(app.most_to_spare(Provider::Claude).is_none());
        let shown = texts(&app);
        assert!(
            !shown.iter().any(|text| text.starts_with("Most to spare")),
            "{shown:?}"
        );
    }

    /// The account new work starts on is tagged for how it was chosen: a
    /// default the reader set, or the one cagents starts on while it
    /// chooses, so neither reads as the advice beside it.
    #[test]
    fn the_account_new_work_starts_on_says_who_chose_it() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let first = app.account_ui.add_managed_fixture(Provider::Claude, 401);
        app.account_ui.add_managed_fixture(Provider::Claude, 402);
        let texts = |app: &Cagents| {
            let (_, layout) = table_layout(&app.account_ui, 1_400.0);
            rendered_texts(
                group(app, Provider::Claude, &layout, None),
                1_400.0 - 2.0 * GUTTER,
            )
        };

        // While cagents chooses, the system login it starts on is tagged
        // for that, and no account reads as a default.
        let system = Account::system(Provider::Claude).id();
        // Listed, as a system login is once its CLI reports usage.
        app.account_ui
            .account_mut(&system)
            .unwrap()
            .usage_for_test()
            .present = true;
        assert_eq!(app.default_account(Provider::Claude).id(), system);
        let starts = app.starts_new_work(Provider::Claude).unwrap();
        assert_eq!(
            starts.tag(&system).map(|(label, _)| label),
            Some("Used for new chats")
        );
        assert!(starts.tag(&first).is_none());
        let shown = texts(&app);
        assert!(!shown.contains(&"Default".to_owned()), "{shown:?}");
        assert!(
            shown.contains(&"Used for new chats".to_owned()),
            "{shown:?}"
        );
        // The status bar's switcher checks the account new work starts on,
        // which says it; the checked row says only that cagents chose it,
        // and the full tag is left to a row the check is not on.
        let switcher = |app: &Cagents, shown: &AccountId| {
            rendered_texts(
                app.account_switcher(Provider::Claude, shown, app.account_ui.now_ms),
                360.0,
            )
        };
        let checked = switcher(&app, &system);
        assert!(
            !checked.contains(&"Used for new chats".to_owned()),
            "{checked:?}"
        );
        assert!(checked.contains(&"Automatic".to_owned()), "{checked:?}");
        let inspected = switcher(&app, &first);
        assert!(
            inspected.contains(&"Used for new chats".to_owned()),
            "{inspected:?}"
        );
        // A managed account is what the switcher lists, so its rows leave
        // that unsaid.
        assert!(
            !inspected.contains(&"Managed account".to_owned()),
            "{inspected:?}"
        );
        // The composer's picker chooses this conversation's account and
        // checks it, so its rows do not name the one new chats use.
        let details: Vec<&str> = app.account_ui.choices(app.settings.account_usage_display).0
            [&Provider::Claude]
            .accounts
            .iter()
            .map(|choice| choice.detail.as_str())
            .collect();
        assert!(
            details.iter().all(|detail| !detail.contains("new chats")),
            "{details:?}"
        );

        let mut registry = app.account_ui.registry.clone();
        registry.set_default(&app.account_ui.account(&first).unwrap().account);
        app.account_ui.set_registry(registry);
        let starts = app.starts_new_work(Provider::Claude).unwrap();
        assert_eq!(starts.tag(&first).map(|(label, _)| label), Some("Default"));
        // A default the reader set is all the check says.
        let checked = switcher(&app, &first);
        assert!(
            !checked
                .iter()
                .any(|text| text == "Default" || text == "Automatic"),
            "{checked:?}"
        );
        let details: Vec<&str> = app.account_ui.choices(app.settings.account_usage_display).0
            [&Provider::Claude]
            .accounts
            .iter()
            .map(|choice| choice.detail.as_str())
            .collect();
        assert!(
            details.iter().all(|detail| !detail.contains("Default")),
            "{details:?}"
        );
        let shown = texts(&app);
        assert_eq!(
            shown.iter().filter(|text| *text == "Default").count(),
            1,
            "{shown:?}"
        );
        assert!(
            !shown.contains(&"Used for new chats".to_owned()),
            "{shown:?}"
        );
    }

    #[test]
    fn remote_device_without_accounts_history_renders_unavailable_copy() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let now = 1_790_000_000_000;
        app.account_ui.now_ms = now;
        let id = Account::system(Provider::Claude).id();
        let account = app.account_ui.account_mut(&id).unwrap();
        account.usage_for_test().present = true;
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        snapshot.windows = vec![UsageWindow {
            key: "weekly".into(),
            kind: account::WindowKind::Weekly,
            label: "Weekly".into(),
            used: 0.4,
            resets_at: Some(unix_seconds(now) + 3 * 86_400),
            span_secs: Some(7 * 86_400),
            binding: false,
        }];
        account.usage_for_test().snapshot = Some(snapshot.clone());

        let input = forecast::Input {
            id: id.clone(),
            name: "claude".into(),
            cache_key: None,
            account: Account::system(Provider::Claude),
            snapshot: Some(snapshot),
            listed: true,
            enabled: true,
            signed_in: true,
        };
        app.account_ui.forecasts = Arc::new(forecast::compute_from_remote_result(
            vec![input],
            Ok(None),
            &forecast::Forecasts::default(),
            now,
            forecast::ChartRange::ThreeDays,
        ));

        for width in [1_400.0, 560.0] {
            let (_, layout) = table_layout(&app.account_ui, width);
            assert!(
                !layout.columns.contains(&Column::Lasts),
                "unavailable remote history should not show a Lasts column at width {width}"
            );
            let shown = rendered_texts(
                group(&app, Provider::Claude, &layout, None),
                width - 2.0 * GUTTER,
            );
            assert!(
                shown.contains(&"Usage history isn't available from this device.".to_owned()),
                "width {width}: {shown:?}"
            );
            assert!(
                !shown.iter().any(|text| text.contains("History starts now")
                    || text.contains("Not enough history")
                    || text.contains("too soon to tell")
                    || text.contains("Weekly forecast")),
                "width {width}: {shown:?}"
            );
        }
    }
}
