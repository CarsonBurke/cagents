//! The Accounts pane: each provider's accounts as a list under the
//! provider's heading, with what each has left this session and this week,
//! the choice of the account new chats start on, and the controls to add,
//! rename and remove accounts.
//!
//! The list follows the card's width rather than the window's: a column the
//! card has no room for is dropped, least useful first, and a card too
//! narrow for columns puts each account's figures on a line of their own.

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
    const LABELS: [&'static str; 3] = ["Most left first", "Soonest reset first", "By name"];
}

/// What is known of the saved chats of an account being removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::app) enum SavedChats {
    #[default]
    Counting,
    Counted(usize),
    /// They couldn't be read, so none can be offered for copying; carries the
    /// reason why counting failed.
    Unavailable(String),
}

/// The pane's own interface state.
#[derive(Debug, Default)]
pub(in crate::app) struct Table {
    pub(in crate::app) sort: Sort,
    /// The row whose menu is open.
    pub(in crate::app) menu: Option<AccountId>,
    /// The provider whose heading's menu is open.
    pub(in crate::app) provider_menu: Option<Provider>,
    /// The row whose menu is asking to confirm a removal.
    pub(in crate::app) confirm_remove: Option<AccountId>,
    /// How many open cards run on the account being removed.
    pub(in crate::app) confirm_in_use: usize,
    /// The saved chats of the managed account being removed.
    pub(in crate::app) confirm_chats: SavedChats,
    /// The account they are copied to first, rather than staying with it.
    pub(in crate::app) confirm_copy_to: Option<AccountId>,
    /// Whether the Codex account whose menu is open has settings of its own,
    /// once that is read, or `None` in place of it from a device that can't
    /// say.
    pub(in crate::app) own_settings: Option<(AccountId, Option<account::home::OwnSettings>)>,
    /// The row whose menu asks whether to give those up.
    pub(in crate::app) confirm_shared: Option<AccountId>,
    /// The account beside the one being removed, whose row takes the keyboard
    /// as that one's goes.
    pub(in crate::app) neighbour: Option<AccountId>,
    pub(in crate::app) add_menu: bool,
    pub(in crate::app) own_codex_config: bool,
    /// The row being renamed, and the name typed so far.
    pub(in crate::app) rename: Option<(AccountId, String)>,
    /// A provider home to link, and the path entered so far.
    pub(in crate::app) link: Option<(Provider, String)>,
    pub(in crate::app) linking: bool,
    /// The providers whose accounts are folded away under their heading.
    pub(in crate::app) collapsed: BTreeSet<Provider>,
    /// Whether the archived accounts are shown under their heading.
    pub(in crate::app) archived: bool,
    /// How far back and ahead the pooled charts reach.
    pub(in crate::app) range: forecast::ChartRange,
}

impl Table {
    pub(in crate::app) fn close_popups(&mut self) {
        self.menu = None;
        self.provider_menu = None;
        self.confirm_remove = None;
        self.confirm_shared = None;
        self.add_menu = false;
        self.neighbour = None;
    }

    pub(in crate::app) fn has_popup(&self) -> bool {
        self.menu.is_some()
            || self.provider_menu.is_some()
            || self.add_menu
            || self.rename.is_some()
            || self.link.is_some()
    }

    /// Lets go of rows whose account is gone.
    pub(in crate::app) fn forget_missing(&mut self, exists: impl Fn(&AccountId) -> bool) {
        if self.menu.as_ref().is_some_and(|id| !exists(id)) {
            self.menu = None;
        }
        if self.confirm_remove.as_ref().is_some_and(|id| !exists(id)) {
            self.confirm_remove = None;
        }
        if self.confirm_shared.as_ref().is_some_and(|id| !exists(id)) {
            self.confirm_shared = None;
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

/// Whichever of the pane's menus is open, where the keyboard goes with it:
/// opening one closes the others.
pub(in crate::app) fn open_menu_id() -> widget::Id {
    widget::Id::new("accounts.open-menu")
}

/// An account row's actions control.
pub(in crate::app) fn menu_id(account: &AccountId) -> widget::Id {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    account.hash(&mut hasher);
    widget::Id::new(format!("accounts.menu.{:016x}", hasher.finish()))
}

/// A provider heading's menu control.
pub(in crate::app) fn provider_menu_id(provider: Provider) -> widget::Id {
    widget::Id::new(format!("accounts.provider-menu.{}", provider.executable()))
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

/// A column of meters, each titled in the provider's heading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    Session,
    Weekly,
    /// One model's own weekly allowance, such as Claude's for one model.
    Model,
    Credits,
}

const GUTTER: f32 = space::L;
const COLUMN_SPACING: f32 = space::L;
/// The choice of account, before each row's name.
const LEADING_WIDTH: f32 = crate::ui_controls::CHOICE_RADIO_WIDTH;
const ACCOUNT_MIN_WIDTH: f32 = 180.0;
/// A row's one control, its menu.
const ACTIONS_WIDTH: f32 = design::COMPACT_CONTROL_SIZE;
/// A provider heading's controls: its history and menu.
const HEADING_ACTIONS_WIDTH: f32 = design::COMPACT_CONTROL_SIZE * 2.0 + design::GRID_UNIT;
const METER_WIDTH: f32 = 176.0;
const NARROW_METER_WIDTH: f32 = 128.0;
/// The widest the list grows: past this a row is a long way to read
/// across, and there is nothing more to show.
const MAX_WIDTH: f32 = 1_200.0;

impl Column {
    /// Every optional column, in the order the list drops them as it
    /// narrows. What an account has left this week and this session matters
    /// most, and stays.
    const DROP_ORDER: [Self; 2] = [Self::Credits, Self::Model];
    /// Left to right: the week belongs first.
    const ORDER: [Self; 4] = [Self::Weekly, Self::Session, Self::Model, Self::Credits];

    /// Whether `account` has something to show in this column. A column no
    /// listed account has anything for is left out rather than drawn as a
    /// line of dashes.
    fn shows(self, account: &AccountState) -> bool {
        let window = |kind| figures(account).and_then(|snapshot| window_of(snapshot, kind));
        // Model pools take the room of the session and weekly columns, the
        // periods their own allowances run over.
        let pooled = !model_pools_of(account).is_empty();
        match self {
            Self::Session => pooled || window(account::WindowKind::Session).is_some(),
            Self::Weekly => pooled || window(account::WindowKind::Weekly).is_some(),
            Self::Model => window(account::WindowKind::Scoped).is_some(),
            Self::Credits => figures(account).is_some_and(|snapshot| snapshot.credits.is_some()),
        }
    }

    fn width(self, meter: f32) -> f32 {
        match self {
            Self::Session | Self::Weekly | Self::Model => meter,
            Self::Credits => 112.0,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Session => "5-hour",
            Self::Weekly => "Week",
            Self::Model => "Model week",
            Self::Credits => "Extra usage",
        }
    }

    fn kind(self) -> Option<account::WindowKind> {
        match self {
            Self::Session => Some(account::WindowKind::Session),
            Self::Weekly => Some(account::WindowKind::Weekly),
            Self::Model => Some(account::WindowKind::Scoped),
            Self::Credits => None,
        }
    }
}

/// Which columns a list `width` wide shows, and how wide a meter is.
#[derive(Debug, Clone, PartialEq)]
struct Layout {
    columns: Vec<Column>,
    meter: f32,
    /// Too narrow for a row of columns: each account's figures go on a
    /// line of their own under its name, each titled.
    stacked: bool,
    /// Too narrow for the pane's title beside its controls.
    compact_toolbar: bool,
}

impl Layout {
    /// How far the meter columns reach, with the room between them.
    fn meters_width(&self) -> f32 {
        let widths = self.columns.iter().map(|column| column.width(self.meter));
        widths.clone().sum::<f32>() + COLUMN_SPACING * (widths.count().max(1) - 1) as f32
    }

    /// Whether a meter is too narrow to say when its window resets beside
    /// when it runs out, so says only the latter.
    fn tight_meters(&self) -> bool {
        self.meter < METER_WIDTH
    }
}

/// Below this the pane's title goes above its controls.
const TOOLBAR_MIN_WIDTH: f32 = 420.0;

#[cfg(test)]
fn layout(width: f32) -> Layout {
    layout_of(width, &Column::ORDER)
}

/// [`Layout`] for a list of the `shown` columns, `width` wide.
fn layout_of(width: f32, shown: &[Column]) -> Layout {
    let available = width.min(MAX_WIDTH) - 2.0 * GUTTER;
    let needed = |columns: &[Column], meter: f32| {
        2.0 * ROW_INSET
            + LEADING_WIDTH
            + ACCOUNT_MIN_WIDTH
            + ACTIONS_WIDTH
            + columns
                .iter()
                .map(|column| column.width(meter) + COLUMN_SPACING)
                .sum::<f32>()
            // Between the choice and the name, and the name and the actions.
            + 2.0 * COLUMN_SPACING
    };
    let compact_toolbar = available < TOOLBAR_MIN_WIDTH;
    let mut columns = Column::ORDER
        .into_iter()
        .filter(|column| shown.contains(column))
        .collect::<Vec<_>>();
    for drop in Column::DROP_ORDER {
        if needed(&columns, METER_WIDTH) <= available {
            return Layout {
                columns,
                meter: METER_WIDTH,
                stacked: false,
                compact_toolbar,
            };
        }
        columns.retain(|column| *column != drop);
    }
    let (meter, stacked) = if needed(&columns, METER_WIDTH) <= available {
        (METER_WIDTH, false)
    } else if needed(&columns, NARROW_METER_WIDTH) <= available {
        (NARROW_METER_WIDTH, false)
    } else {
        (NARROW_METER_WIDTH, true)
    };
    Layout {
        columns,
        meter,
        stacked,
        compact_toolbar,
    }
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
/// have lines of their own, under the pool's name.
fn window_of(snapshot: &UsageSnapshot, kind: account::WindowKind) -> Option<&UsageWindow> {
    account::tightest(
        snapshot
            .windows
            .iter()
            .filter(|window| window.kind == kind && account::model_pool(window).is_none()),
    )
}

/// The tightest of one model `pool`'s windows over a session, or over
/// anything longer, for its line's session and week meters. A pool's
/// windows are all its own allowances, told apart by how long they run.
fn pool_window<'s>(
    snapshot: &'s UsageSnapshot,
    pool: &str,
    session: bool,
) -> Option<&'s UsageWindow> {
    const DAY: u64 = 86_400;
    account::tightest(snapshot.windows.iter().filter(|window| {
        account::model_pool(window) == Some(pool)
            && match window.kind {
                account::WindowKind::Session => session,
                account::WindowKind::Weekly => !session,
                account::WindowKind::Scoped | account::WindowKind::Other => {
                    window.span_secs.is_some_and(|span| span <= DAY) == session
                }
            }
    }))
}

/// The model pools an account's figures name, main pool first and otherwise
/// in the provider's order.
fn model_pools_of(account: &AccountState) -> Vec<&str> {
    let mut pools: Vec<&str> = Vec::new();
    for pool in figures(account)
        .into_iter()
        .flat_map(|snapshot| snapshot.ordered_windows())
        .filter_map(account::model_pool)
    {
        if !pools.contains(&pool) {
            pools.push(pool);
        }
    }
    pools
}

/// How one account compares with another under `sort`, ties broken by
/// name so the order never flickers between two equal rows.
fn order(state: &State, sort: Sort, left: &AccountState, right: &AccountState) -> Ordering {
    let name = |account: &AccountState| state.display_name(account).to_lowercase();
    let by_name = || name(left).cmp(&name(right));
    // Rows with no figures go last in either figure order, and so does one
    // whose figure isn't a number: calling it equal to every other would
    // leave no order for the sort to find.
    let figure = |value: Option<f64>| value.filter(|value| !value.is_nan());
    let last = |left, right, descending: bool| match (figure(left), figure(right)) {
        (Some(left), Some(right)) => {
            let ordering = left.total_cmp(&right);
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
    // The shorter limit never moves an account in this order.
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
    let shown: Vec<Column> = Column::ORDER
        .into_iter()
        .filter(|column| {
            providers.iter().any(|provider| {
                state
                    .of(*provider)
                    .any(|account| listed(state, account) && column.shows(account))
            })
        })
        .collect();
    // With no figures anywhere, the week and session keep their room for
    // what each row says in their place, such as that it is signed out.
    if shown.is_empty() {
        vec![Column::Weekly, Column::Session]
    } else {
        shown
    }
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

/// Whether `account`'s row has its actions control, and so can take the
/// keyboard.
fn has_menu(state: &State, account: &AccountState) -> bool {
    !account.account.is_brokered() && !state.removing.contains(&account.id)
}

/// The account whose row takes the keyboard once `id`'s goes: the next one in
/// its list, or the one before the last.
pub(super) fn neighbour(state: &State, id: &AccountId) -> Option<AccountId> {
    let provider = state.account(id)?.account.provider;
    let rows = rows(state, provider, state.table.sort);
    let at = rows.iter().position(|account| account.id == *id)?;
    rows[at + 1..]
        .iter()
        .chain(rows[..at].iter().rev())
        .find(|account| has_menu(state, account))
        .map(|account| account.id.clone())
}

/// The control that takes the keyboard from a row that goes: the actions of
/// the account beside one removed while they are drawn, or else Add account.
fn leaving_focus(state: &State) -> widget::Id {
    state
        .table
        .neighbour
        .as_ref()
        .and_then(|id| state.account(id))
        .filter(|account| {
            let provider = account.account.provider;
            !state.table.collapsed.contains(&provider)
                && has_menu(state, account)
                && rows(state, provider, state.table.sort)
                    .iter()
                    .any(|row| row.id == account.id)
        })
        .map_or_else(add_id, |account| menu_id(&account.id))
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

/// Whether `provider`'s accounts show figures, rather than a line each
/// saying it reports none: such providers are listed together, after the
/// rest, rather than each under a heading with nothing to title.
fn reports_figures(provider: Provider) -> bool {
    account::reports_usage_limits(provider)
}

/// The providers the pane has a heading for, and the layout their columns
/// share at `width`.
fn table_layout(state: &State, width: f32) -> (Vec<Provider>, Layout) {
    let providers = grouped_providers(state);
    let layout = layout_of(width, &shown_columns(state, &providers));
    (providers, layout)
}

fn table(app: &Cagents, width: f32) -> Element<'_, Message> {
    let state = &app.account_ui;
    let (providers, layout) = table_layout(state, width);
    let project = app.accounts_project();
    let mut sections: Vec<Element<'_, Message>> =
        vec![toolbar(state, &layout, app.codex_browser_busy())];
    if let Some((provider, path)) = &state.table.link {
        sections.push(link_form(state, *provider, path));
    }
    let (grouped, unreported): (Vec<Provider>, Vec<Provider>) =
        providers.into_iter().partition(|provider| {
            reports_figures(*provider)
                || state.installed.get(provider) == Some(&false)
                || state.logins.iter().any(|login| login.provider == *provider)
        });
    for provider in grouped {
        sections.push(group(app, provider, &layout, project));
    }
    if let Some(unreported) = unreported_list(app, &unreported, &layout, project) {
        sections.push(unreported);
    }
    if let Some(archived) = archived_section(state) {
        sections.push(archived);
    }
    if let Some(turned_off) = turned_off(state) {
        sections.push(turned_off);
    }
    // Rows go as accounts are archived or removed and sign-ins end, some
    // time after the press that asked for it.
    let sections = crate::interaction::region_focus_fallback(
        widget::column::with_children(sections)
            .spacing(space::XL)
            .max_width(MAX_WIDTH),
        crate::interaction::Watch::Leaving,
        leaving_focus(state),
    );
    widget::scrollable(
        widget::container(sections)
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

/// The pane's title with its sort order and Add account, both drawn as
/// the same family of controls.
fn toolbar<'a>(state: &'a State, layout: &Layout, browser_busy: bool) -> Element<'a, Message> {
    let action = |action| Message::AccountUi(action);
    let sort = crate::interaction::tooltip(
        crate::ui_controls::field::select(
            &Sort::LABELS[..],
            Sort::ALL.iter().position(|sort| *sort == state.table.sort),
            |index| Message::AccountUi(Action::Sort(Sort::ALL[index])),
        )
        .name("Sort accounts"),
        "Sort accounts",
    );
    let add_button = crate::ui_controls::button::secondary("Add account")
        .icon(Icon::Plus)
        .id(add_id())
        .on_press(action(Action::AddMenu(!state.table.add_menu)));
    // With every provider accounts can be added to turned off there is
    // nothing to add.
    let add = state.can_add_account().then(|| {
        crate::ui_controls::popover(
            add_button,
            state.table.add_menu.then(|| add_menu(state, browser_busy)),
            widget::popover::Position::Bottom,
            crate::ui_controls::Close::new(action(Action::AddMenu(false)), add_id(), |opener| {
                action(Action::Escape(opener))
            }),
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
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into()
    };
    // A narrow pane gives the title its own line and puts the controls, at
    // the same right edge, under it.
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
    if device.is_some() {
        header.push(
            iced::widget::Space::new()
                .height(design::rhythm::TITLE_TO_DESCRIPTION)
                .into(),
        );
        header
            .push(design::description("Showing or hiding agents applies to this computer.").into());
    }
    if let Some(controls) = below {
        header.push(iced::widget::Space::new().height(space::M).into());
        header.push(controls);
    }
    widget::column::with_children(header).into()
}

/// The accounts hidden from new work, folded away until asked for, each with
/// the way to list it again.
fn archived_section(state: &State) -> Option<Element<'_, Message>> {
    let accounts: Vec<&AccountState> = state.archived().collect();
    if accounts.is_empty() {
        return None;
    }
    let shown = state.table.archived;
    let heading = line(
        crate::ui_controls::icon_button(
            if shown {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            },
            if shown {
                "Hide archived accounts"
            } else {
                "Show archived accounts"
            },
        )
        .compact()
        .on_press(Message::AccountUi(Action::ShowArchived(!shown)))
        .into(),
        widget::row::with_children(vec![
            design::heading("Archived").into(),
            design::caption(accounts.len().to_string()).into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into(),
        Vec::new(),
        iced::widget::Space::new().into(),
        ACTIONS_WIDTH,
        design::ROW_HEIGHT,
    );
    if !shown {
        return Some(heading);
    }
    let lines = accounts
        .into_iter()
        .map(|account| archived_row(state, account))
        .collect();
    Some(
        widget::column::with_children(vec![heading, card(lines)])
            .spacing(space::XS)
            .into(),
    )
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
                    .font_size(design::text_caption() as u16)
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

/// Installs `provider`, or says that it is being installed and shows where.
fn install_button<'a>(state: &State, provider: Provider) -> Element<'a, Message> {
    let installing = state.installing(provider);
    let button = crate::ui_controls::button::secondary(format!("Install {}", provider.label()))
        .instead("Installing…", installing)
        .on_press(Message::AccountUi(Action::Install(provider)));
    if installing {
        crate::interaction::tooltip(button, "Show its tab")
    } else {
        button.into()
    }
}

/// The ways to add an account, for each provider in use that accounts can
/// be added to.
fn add_menu<'a>(state: &'a State, browser_busy: bool) -> Element<'a, Message> {
    let action = |action| Message::AccountUi(action);
    let missing = |provider| state.cli_missing(provider);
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
                if missing(Provider::Codex) {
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
            .on_press_maybe((!browser_busy || missing(Provider::Codex)).then(|| {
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
        // A device always signs in with a code, which the item above does.
        if device.is_none() && !missing(Provider::Codex) {
            items.push(
                crate::ui_controls::popover_item(
                    crate::ui_controls::provider_icon(Provider::Codex),
                    "ChatGPT (Codex) with a code",
                    "Sign in on another device with a one-time code",
                    action(Action::Add {
                        provider: Provider::Codex,
                        device: true,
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
    // The form these open holds one home until it is added or refused.
    let linking = state.table.linking;
    for (used, provider, title) in [
        (claude, Provider::Claude, "Existing Claude home"),
        (codex, Provider::Codex, "Existing Codex home"),
        (
            antigravity,
            Provider::Antigravity,
            "Existing Antigravity home",
        ),
    ] {
        if used {
            let start = action(Action::LinkStart(provider));
            items.push(
                crate::ui_controls::popover_item(
                    crate::ui_controls::provider_icon(provider),
                    title,
                    if linking {
                        Cow::Borrowed("Another home is still being added")
                    } else {
                        existing_home(provider)
                    },
                    start.clone(),
                )
                .on_press_maybe((!linking).then_some(start))
                .into(),
            );
        }
    }
    // What follows the rows isn't one of them: the pointer rings none of it.
    let mut items = vec![
        crate::ui_controls::pointer_moves_focus(
            widget::column::with_children(items).spacing(space::XXS),
        ),
        design::horizontal_rule(),
    ];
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
    widget::container(widget::column::with_children(items).spacing(space::XXS))
        .id(open_menu_id())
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
        note.push_str(" Each Antigravity account keeps its own chats.");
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
            design::caption(format!("Choose the folder {name} keeps its chats and settings in. They stay where they are, and removing the account from cagents leaves them there."))
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
            crate::ui_controls::field::text("Full path to the folder", path)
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

/// A provider's heading: its fold, glyph and name, the titles of the
/// meter columns beneath, and its controls.
fn heading<'a>(
    app: &'a Cagents,
    provider: Provider,
    layout: &Layout,
    titled: bool,
    notice: Option<String>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    let action = |action| Message::AccountUi(action);
    let collapsed = state.table.collapsed.contains(&provider);
    let missing = state.cli_missing(provider);
    let leading: Element<'a, Message> = if notice.is_some() {
        iced::widget::Space::new().into()
    } else {
        crate::ui_controls::icon_button(
            if collapsed {
                Icon::ChevronRight
            } else {
                Icon::ChevronDown
            },
            format!(
                "{} {} accounts",
                if collapsed { "Show" } else { "Hide" },
                provider.label()
            ),
        )
        .compact()
        .on_press(action(Action::Collapse(provider)))
        .into()
    };
    let mut name: Vec<Element<'a, Message>> = vec![
        widget::icon(crate::ui_controls::provider_icon(provider))
            .size(design::ROW_ICON_SIZE)
            .into(),
        design::heading(provider.label())
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
    ];
    // A heading with nothing under it says why, with the remedy beside it;
    // a card under it says so itself.
    if let Some(notice) = notice {
        name.push(crate::ui_controls::FadeText::caption(notice).into());
        if missing {
            name.push(install_button(state, provider));
        }
    }
    let name = widget::row::with_children(name)
        .spacing(space::S)
        .align_y(Alignment::Center);
    let mut controls: Vec<Element<'a, Message>> = Vec::new();
    // Folded, there is no history in view for the control to show or hide.
    if !missing && !collapsed && state.forecasts.providers.contains_key(&provider) {
        let shown = app.shows_usage_history(provider);
        let empty = !app.has_usage_history(provider);
        controls.push(
            crate::ui_controls::icon_button(
                Icon::History,
                format!(
                    "{} {} usage history",
                    if shown { "Hide" } else { "Show" },
                    provider.label()
                ),
            )
            .name(format!("{} usage history", provider.label()))
            .compact()
            .pressed(shown)
            .disabled_reason(if state.forecasts.history_unavailable {
                "Usage history isn't available from this device"
            } else {
                "Nothing to chart yet"
            })
            .on_press_maybe((!empty).then(|| action(Action::History(provider))))
            .into(),
        );
    }
    controls.push(provider_menu(state, provider));
    let controls = widget::row::with_children(controls)
        .spacing(design::GRID_UNIT)
        .align_y(Alignment::Center);
    let mut cells: Vec<(f32, Element<'a, Message>)> = Vec::new();
    if titled && !collapsed && !layout.stacked {
        cells = layout
            .columns
            .iter()
            .map(|column| {
                (
                    column.width(layout.meter),
                    design::caption(column.title())
                        .wrapping(cosmic::iced::widget::text::Wrapping::None)
                        .into(),
                )
            })
            .collect();
        // The heading's controls are wider than a row's, so they take
        // their room from the last title's cell rather than moving it.
        if let Some((width, _)) = cells.last_mut() {
            *width -= HEADING_ACTIONS_WIDTH - ACTIONS_WIDTH;
        }
    }
    line(
        leading,
        name.into(),
        cells,
        widget::container(controls)
            .width(HEADING_ACTIONS_WIDTH)
            .align_x(iced::alignment::Horizontal::Right)
            .into(),
        HEADING_ACTIONS_WIDTH,
        design::ROW_HEIGHT,
    )
}

/// A provider heading's menu: what applies to the provider as a whole.
fn provider_menu<'a>(state: &State, provider: Provider) -> Element<'a, Message> {
    let action = |action| Message::AccountUi(action);
    let open = state.table.provider_menu == Some(provider);
    crate::ui_controls::popover(
        crate::ui_controls::icon_button(Icon::More, format!("{} actions", provider.label()))
            .compact()
            .id(provider_menu_id(provider))
            .on_press(action(Action::ProviderMenu((!open).then_some(provider)))),
        open.then(|| {
            widget::container(crate::ui_controls::pointer_moves_focus(
                widget::column::with_children(vec![turn_off_item(provider)]),
            ))
            .id(open_menu_id())
            .width(300)
            .into()
        }),
        widget::popover::Position::Bottom,
        crate::ui_controls::Close::new(
            action(Action::ProviderMenu(None)),
            provider_menu_id(provider),
            |opener| action(Action::Escape(opener)),
        ),
    )
}

/// The menu item that turns `provider` off.
fn turn_off_item<'a>(provider: Provider) -> Element<'a, Message> {
    crate::ui_controls::popover_item(
        Icon::Hide,
        format!("Turn off {}", provider.label()),
        "Stop offering it and checking its accounts' usage. Turn it on again below the list.",
        use_provider(provider, false),
    )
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
    // A provider that isn't installed here and has no accounts is a line,
    // not a card: what it lacks, and the way to get it, in its heading.
    let missing = state.cli_missing(provider);
    if missing
        && count == 0
        && logins.is_empty()
        && (provider != Provider::Omp || state.omp_problem().is_none())
    {
        let notice = match crate::device::selected() {
            Some(device) => super::missing_device_cli(provider, &device.name),
            None => format!("{} isn’t installed", probe::cli_name(provider)),
        };
        return heading(app, provider, layout, false, Some(notice));
    }
    // Titles stand over figures: with every account signed out, unchecked or
    // out of usage, there are none beneath to title.
    let titled = rows
        .iter()
        .any(|account| problem(state, account, state.now_ms).is_none());
    let heading = heading(app, provider, layout, titled, None);
    if state.table.collapsed.contains(&provider) {
        return heading;
    }

    let mut lines: Vec<Element<'a, Message>> = Vec::new();
    // A missing CLI leaves the heading without the control that hides it.
    if !missing
        && app.shows_usage_history(provider)
        && let Some(summary) = pool_summary(app, provider)
    {
        lines.push(summary);
    }
    // The choice of the account new chats start on, where there is one.
    let choosing = state.starts_new_work(provider, state.now_ms);
    if let Some(starts) = &choosing {
        lines.push(automatic_row(provider, starts.default.is_none()));
    }
    // Where the pane's project has an account of its own, cagents' pick
    // outside it is not where its new chats start, so no row is marked
    // as in use; the project's own account has its name beside it instead.
    let project_decides = app.project_decides(provider);
    let suggestion = suggestion(app, provider);
    for account in &rows {
        let choice = choosing
            .as_ref()
            .map(|starts| match choice_of(starts, account) {
                crate::ui_controls::Choice::InUse if project_decides => {
                    crate::ui_controls::Choice::Off
                }
                choice => choice,
            });
        lines.push(row(
            app,
            account,
            layout,
            project,
            choice,
            suggestion
                .filter(|(pinned, _)| *pinned == &account.id)
                .map(|(_, next)| next),
        ));
    }
    for login in logins {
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
                    "{}. Install runs its maker's own command there.",
                    super::missing_device_cli(provider, &device.name)
                ),
                None => format!(
                    "{} isn't installed on this computer. Install runs its maker's own command in a terminal.",
                    probe::cli_name(provider)
                ),
            },
            None => format!(
                "No {} account yet. {} signs in with its own login, in a terminal here.",
                provider.label(),
                probe::cli_name(provider),
            ),
        };
        let mut notice: Vec<Element<'a, Message>> = vec![
            design::caption(notice)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .width(Length::Fill)
                .into(),
        ];
        if missing {
            notice.push(install_button(state, provider));
        }
        lines.push(
            widget::container(
                widget::row::with_children(notice)
                    .spacing(space::M)
                    .align_y(Alignment::Center),
            )
            .padding([space::M, ROW_INSET])
            .into(),
        );
    }
    widget::column::with_children(vec![heading, card(lines)])
        .spacing(space::XS)
        .into()
}

/// `lines` on a card, with a rule between each and the next.
fn card<'a>(lines: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    let mut ruled = Vec::with_capacity(lines.len() * 2);
    for (index, line) in lines.into_iter().enumerate() {
        if index > 0 {
            ruled.push(design::horizontal_rule());
        }
        ruled.push(line);
    }
    widget::container(widget::column::with_children(ruled))
        .width(Length::Fill)
        .class(design::surface(
            Some(design::raised),
            [design::RADIUS_M; 4],
            true,
        ))
        .into()
}

/// How `account`'s choice of where new chats start is drawn: the reader's
/// choice, the one cagents made because it chooses or because the reader's
/// is out, or neither.
fn choice_of(starts: &StartsNewWork, account: &AccountState) -> crate::ui_controls::Choice {
    use crate::ui_controls::Choice;
    if starts.default.as_ref() == Some(&account.id) {
        Choice::Chosen
    } else if starts.chose(&account.id) {
        Choice::InUse
    } else {
        Choice::Off
    }
}

mod rows;
use rows::*;
pub(in crate::app) use rows::{
    forget_cancel_id, forget_confirm_id, forget_item_id, own_settings_cancel_id,
    own_settings_confirm_id, own_settings_item_id, own_settings_key,
};

#[cfg(test)]
pub(in crate::app) mod tests;
