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
    pub(in crate::app) add_menu: bool,
    pub(in crate::app) own_codex_config: bool,
    /// The row being renamed, and the name typed so far.
    pub(in crate::app) rename: Option<(AccountId, String)>,
    /// A provider home to link, and the path entered so far.
    pub(in crate::app) link: Option<(Provider, String)>,
    pub(in crate::app) linking: bool,
    /// The providers whose accounts are folded away under their heading.
    pub(in crate::app) collapsed: BTreeSet<Provider>,
    /// The providers whose usage history is shown above their accounts.
    pub(in crate::app) history: BTreeSet<Provider>,
    /// How far back and ahead the pooled charts reach.
    pub(in crate::app) range: forecast::ChartRange,
}

impl Table {
    pub(in crate::app) fn close_popups(&mut self) {
        self.menu = None;
        self.provider_menu = None;
        self.confirm_remove = None;
        self.add_menu = false;
    }

    pub(in crate::app) fn has_popup(&self) -> bool {
        self.menu.is_some()
            || self.provider_menu.is_some()
            || self.add_menu
            || self.rename.is_some()
            || self.link.is_some()
    }

    /// Closes the innermost thing open, as Escape does: a popup, and
    /// otherwise a rename in progress.
    pub(in crate::app) fn escape(&mut self) {
        if self.menu.is_some() || self.provider_menu.is_some() || self.add_menu {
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
/// A provider heading's controls: its history, add and menu.
const HEADING_ACTIONS_WIDTH: f32 = design::COMPACT_CONTROL_SIZE * 3.0 + design::GRID_UNIT * 2.0;
const METER_WIDTH: f32 = 176.0;
const NARROW_METER_WIDTH: f32 = 128.0;
/// The widest the list grows: past this a row is a long way to read
/// across, and there is nothing more to show.
const MAX_WIDTH: f32 = 1_200.0;

impl Column {
    /// Every optional column, in the order the list drops them as it
    /// narrows. What an account has left this session and this week matters
    /// most, and stays.
    const DROP_ORDER: [Self; 2] = [Self::Credits, Self::Model];
    /// Left to right.
    const ORDER: [Self; 4] = [Self::Session, Self::Weekly, Self::Model, Self::Credits];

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
            Self::Session => "Session",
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
    // With no figures anywhere, the session and week keep their room for
    // what each row says in their place, such as that it is signed out.
    if shown.is_empty() {
        vec![Column::Session, Column::Weekly]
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
    if let Some(turned_off) = turned_off(state) {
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

/// The pane's title with its sort order and Add account, both drawn as
/// the same family of controls.
fn toolbar<'a>(state: &'a State, layout: &Layout, browser_busy: bool) -> Element<'a, Message> {
    let action = |action| Message::AccountUi(action);
    let sort = crate::interaction::tooltip(
        crate::ui_controls::field::select(
            &Sort::LABELS[..],
            Sort::ALL.iter().position(|sort| *sort == state.table.sort),
            |index| Message::AccountUi(Action::Sort(Sort::ALL[index])),
        ),
        "Sort accounts",
    );
    let add_button = crate::ui_controls::button::secondary("Add account")
        .icon(Icon::Plus)
        .id(add_id())
        .on_press(action(Action::AddMenu(!state.table.add_menu)));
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
        header.push(
            design::description("Showing or hiding providers applies to this computer.").into(),
        );
    }
    if let Some(controls) = below {
        header.push(iced::widget::Space::new().height(space::M).into());
        header.push(controls);
    }
    widget::column::with_children(header).into()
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
    let missing = state.installed.get(&provider) == Some(&false);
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
        if missing && super::install_url(provider).is_some() {
            name.push(
                crate::ui_controls::button::secondary(format!("Install {}", provider.label()))
                    .on_press(action(Action::Install(provider)))
                    .into(),
            );
        }
    }
    let name = widget::row::with_children(name)
        .spacing(space::S)
        .align_y(Alignment::Center);
    let mut controls: Vec<Element<'a, Message>> = Vec::new();
    if !missing && state.forecasts.providers.contains_key(&provider) {
        let shown = state.table.history.contains(&provider);
        controls.push(
            crate::ui_controls::icon_button(
                Icon::History,
                format!("{} usage history", provider.label()),
            )
            .compact()
            .pressed(shown)
            .on_press(action(Action::History(provider)))
            .into(),
        );
    }
    if Account::PROVIDERS.contains(&provider) && !missing {
        controls.push(
            crate::ui_controls::icon_button(
                Icon::Plus,
                format!(
                    "Add {} {} account",
                    article(provider, false),
                    provider.label()
                ),
            )
            .compact()
            .on_press(action(Action::Add {
                provider,
                device: false,
            }))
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
        return heading(app, provider, layout, false, Some(notice));
    }
    let heading = heading(app, provider, layout, count > 0, None);
    if state.table.collapsed.contains(&provider) {
        return heading;
    }

    let mut lines: Vec<Element<'a, Message>> = Vec::new();
    if state.table.history.contains(&provider)
        && let Some(summary) = pool_summary(app, provider)
    {
        lines.push(summary);
    }
    // The choice of the account new chats start on, where there is one.
    let choosing = state.starts_new_work(provider, state.now_ms);
    if let Some(starts) = &choosing {
        lines.push(automatic_row(provider, starts.automatic));
    }
    // Where the pane's project has an account of its own, cagents' pick
    // outside it is not where its new chats start, so no row is marked
    // as in use; the project's own account has its name beside it instead.
    let project_decides = choosing.is_some() && app.starts_new_work(provider).is_none();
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
                    "{}. Install it there; Accounts will pick it up automatically.",
                    super::missing_device_cli(provider, &device.name)
                ),
                None => format!(
                    "{} CLI not found on PATH. Install it; Accounts will pick it up automatically.",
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
        if missing && super::install_url(provider).is_some() {
            notice.push(
                crate::ui_controls::button::secondary(format!("Install {}", provider.label()))
                    .on_press(Message::AccountUi(Action::Install(provider)))
                    .into(),
            );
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
/// choice, the one cagents made while it chooses, or neither.
fn choice_of(starts: &StartsNewWork, account: &AccountState) -> crate::ui_controls::Choice {
    use crate::ui_controls::Choice;
    match (starts.account == account.id, starts.automatic) {
        (false, _) => Choice::Off,
        (true, false) => Choice::Chosen,
        (true, true) => Choice::InUse,
    }
}

/// The first of a provider's choices of account: leaving it to cagents.
fn automatic_row<'a>(provider: Provider, chosen: bool) -> Element<'a, Message> {
    let radio = crate::interaction::tooltip(
        crate::ui_controls::choice_radio(
            if chosen {
                crate::ui_controls::Choice::Chosen
            } else {
                crate::ui_controls::Choice::Off
            },
            format!("Choose the {} account automatically", provider.label()),
            Some(Message::AccountUi(Action::SetAutomatic(provider))),
        ),
        "New chats move to another account when one runs out",
    );
    line(
        radio,
        design::body("Automatic").into(),
        Vec::new(),
        iced::widget::Space::new().into(),
        ACTIONS_WIDTH,
        AUTOMATIC_ROW_HEIGHT,
    )
}

/// Where the reader set `provider`'s new chats to start on an account that
/// is running out while another has more to spare: that account, and the
/// one with more.
fn suggestion(app: &Cagents, provider: Provider) -> Option<(&AccountId, &forecast::NextUp)> {
    let state = &app.account_ui;
    if state.registry.automatic(provider) {
        return None;
    }
    let pinned = state
        .of(provider)
        .find(|account| state.registry.is_default(&account.account))?;
    let next = state.forecasts.next_up.get(&provider)?;
    let alternative = state.account(&next.account)?;
    if next.account == pinned.id
        || !listed(state, alternative)
        || state.login_conflict(alternative).is_some()
    {
        return None;
    }
    let forecast = state.forecasts.accounts.get(&pinned.id);
    let running_out = [
        forecast.and_then(|forecast| forecast.session.as_ref()),
        forecast.and_then(|forecast| forecast.weekly.as_ref()),
    ]
    .into_iter()
    .flatten()
    .any(|window| {
        matches!(
            window.verdict,
            Verdict::RunsOut { .. } | Verdict::Exhausted { .. }
        )
    });
    let limited = pinned.usage().snapshot.as_ref().is_some_and(|snapshot| {
        matches!(
            summary_status(snapshot, state.now_ms),
            UsageStatus::Limited | UsageStatus::Warning
        )
    });
    (running_out || limited).then_some((&pinned.id, next))
}

/// A list line: the leading choice, the account filling what the fixed
/// columns leave, the fixed columns, and the actions `actions_width` wide.
fn line<'a>(
    leading: Element<'a, Message>,
    account: Element<'a, Message>,
    cells: Vec<(f32, Element<'a, Message>)>,
    actions: Element<'a, Message>,
    actions_width: f32,
    height: f32,
) -> Element<'a, Message> {
    let mut items: Vec<Element<'a, Message>> = vec![
        widget::container(leading)
            .width(LEADING_WIDTH)
            .center_x(LEADING_WIDTH)
            .center_y(Length::Fill)
            .into(),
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
            .width(actions_width)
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

const ROW_HEIGHT: f32 = 56.0;
const AUTOMATIC_ROW_HEIGHT: f32 = 44.0;
const POOL_ROW_HEIGHT: f32 = 44.0;
/// Where an account's name begins in its row: past the line's padding and
/// the choice before the name.
const NAME_INSET: f32 = ROW_INSET + LEADING_WIDTH + COLUMN_SPACING;
/// From the card's edge to an account's choice.
const ROW_INSET: f32 = space::S;

/// A plan as the row states it under its provider's heading, which already
/// says whose plan it is: Antigravity's "Google AI Pro" is "Pro".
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

/// What stands in an account's figures' place while it has none worth
/// reading, with the way to put it right.
struct Problem {
    icon: Icon,
    text: String,
    /// What the words alone leave out, such as the error a check returned.
    tip: Option<String>,
    /// The remedy, as a button beside the words.
    remedy: Option<(&'static str, Option<Message>)>,
    /// The state is something cagents is doing, so a spinner leads it.
    busy: bool,
}

/// What stands in `account`'s figures' place, if anything.
fn problem(state: &State, account: &AccountState, now: Millis) -> Option<Problem> {
    let id = &account.id;
    let usage = account.usage();
    if let Some(conflict) = state.login_conflict(account) {
        return Some(Problem {
            icon: Icon::Warning,
            text: conflict.label().to_owned(),
            tip: Some(conflict.detail()),
            remedy: (!account.account.is_brokered()).then(|| {
                (
                    "Review",
                    Some(Message::AccountUi(Action::Menu(Some(id.clone())))),
                )
            }),
            busy: false,
        });
    }
    let refreshing = account.schedule().in_flight(now) || account.queued.is_some();
    let snapshot = usage.snapshot.as_ref();
    if snapshot.is_some_and(|snapshot| snapshot.status == UsageStatus::NeedsLogin) {
        return Some(Problem {
            icon: Icon::Warning,
            text: "Signed out".to_owned(),
            tip: snapshot.and_then(|snapshot| snapshot.detail.clone()),
            remedy: (!account.account.is_brokered()).then(|| {
                (
                    "Sign in again",
                    Some(Message::AccountUi(Action::SignIn(id.clone()))),
                )
            }),
            busy: false,
        });
    }
    let Some(snapshot) = figures(account) else {
        if usage.failure.is_some() {
            return Some(if refreshing {
                Problem {
                    icon: Icon::Refresh,
                    text: "Checking…".to_owned(),
                    // The row says what failed beneath it.
                    tip: None,
                    remedy: None,
                    busy: true,
                }
            } else {
                Problem {
                    icon: Icon::Error,
                    text: "Couldn't check usage".to_owned(),
                    // The row says what failed beneath it.
                    tip: None,
                    remedy: Some((
                        "Try again",
                        account
                            .schedule()
                            .manual_ready(now)
                            .then(|| Message::AccountUi(Action::Refresh(id.clone()))),
                    )),
                    busy: false,
                }
            });
        }
        return Some(match snapshot {
            Some(snapshot) => Problem {
                icon: Icon::Unavailable,
                text: "Unavailable".to_owned(),
                tip: snapshot.detail.clone(),
                remedy: None,
                busy: false,
            },
            None => Problem {
                icon: Icon::Refresh,
                text: "Checking…".to_owned(),
                tip: None,
                remedy: None,
                busy: true,
            },
        });
    };
    if let Some(reason) = unread_limits(account.account.provider, snapshot) {
        return Some(Problem {
            icon: Icon::Unavailable,
            text: "Usage unavailable".to_owned(),
            tip: Some(reason),
            remedy: None,
            busy: false,
        });
    }
    if summary_status(snapshot, now) == UsageStatus::Limited {
        let now_seconds = unix_seconds(now);
        let back = snapshot
            .binding_window()
            .or_else(|| account.headline(now))
            .and_then(|window| window.resets_at)
            .filter(|reset| *reset > now_seconds)
            .map(|reset| account::format_local_moment(reset, now_seconds));
        let used_up = if account::reports_usage_limits(account.account.provider) {
            "Used up"
        } else {
            "No allowance"
        };
        return Some(Problem {
            icon: Icon::UsageLimit,
            text: match back {
                Some(back) => format!("{used_up} · back {back}"),
                None => used_up.to_owned(),
            },
            tip: snapshot.detail.clone(),
            remedy: None,
            busy: false,
        });
    }
    None
}

/// A [`Problem`] in the room of an account's figures.
fn problem_cell<'a>(problem: Problem) -> Element<'a, Message> {
    let glyph: Element<'a, Message> = if problem.busy {
        crate::ui_controls::activity_spinner(
            f32::from(design::COMPACT_ICON_SIZE + 2),
            design::muted_color,
        )
    } else {
        widget::icon(problem.icon.handle())
            .size(design::COMPACT_ICON_SIZE + 2)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                iced::widget::svg::Style {
                    color: Some(design::warning_color(theme)),
                }
            })))
            .into()
    };
    let words = design::body(problem.text.clone())
        .class(cosmic::theme::Text::Custom(design::muted_text))
        .wrapping(cosmic::iced::widget::text::Wrapping::None);
    let state: Element<'a, Message> = widget::row::with_children(vec![glyph, words.into()])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into();
    // What the pointer reads in the tooltip, a screen reader hears with the
    // words.
    let state = match problem.tip {
        Some(tip) => crate::interaction::tooltip(
            crate::ui_controls::labelled(state, format!("{}. {tip}", problem.text)),
            tip,
        ),
        None => state,
    };
    let mut items = vec![state, iced::widget::Space::new().width(Length::Fill).into()];
    if let Some((label, press)) = problem.remedy {
        // A remedy that can't be pressed yet says why.
        items.push(
            crate::ui_controls::button::secondary(label)
                .on_press_maybe(press)
                .disabled_reason("Checked moments ago")
                .into(),
        );
    }
    widget::row::with_children(items)
        .spacing(space::S)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into()
}

/// A meter: what is left of a window, its bar, and when it resets or,
/// where its forecast has it run out (or perhaps run out) before then, when
/// it runs out.
#[allow(clippy::too_many_arguments)]
fn meter<'a>(
    window: Option<&UsageWindow>,
    forecast: Option<&WindowForecast>,
    title: Option<&'a str>,
    now: Millis,
    mode: AccountUsageDisplay,
    account: Option<&AccountState>,
    dim: bool,
    narrow: bool,
) -> Element<'a, Message> {
    let titled = |figure: Element<'a, Message>| -> Element<'a, Message> {
        match title {
            Some(title) => widget::row::with_children(vec![
                design::caption(title)
                    .wrapping(cosmic::iced::widget::text::Wrapping::None)
                    .into(),
                figure,
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
            None => figure,
        }
    };
    let Some(window) = window else {
        return titled(dash());
    };
    let figure = usage_figure(window.used, mode);
    let percent = match mode {
        AccountUsageDisplay::Left => figure
            .text
            .strip_suffix(" left")
            .unwrap_or(&figure.text)
            .to_owned(),
        AccountUsageDisplay::Used => figure.text.clone(),
    };
    let mut percent = design::body(percent).wrapping(cosmic::iced::widget::text::Wrapping::None);
    if dim {
        percent = percent.class(cosmic::theme::Text::Custom(design::faint_text));
    }
    let now_seconds = unix_seconds(now) as u64;
    let countdown = reset_countdown(window, now);
    // When the forecast has the window run out before it resets, or only
    // its fastest plausible pace does. Without a forecast to go by, a
    // window near its limit says only that it is low; one the forecast has
    // lasting until its reset needs no warning, however little is left.
    let low = !dim
        && account.is_some_and(|account| {
            matches!(
                account.usage_tone(window, now),
                ChipTone::Low | ChipTone::Exhausted
            )
        });
    let warning = match forecast.map(|forecast| forecast.verdict) {
        Some(Verdict::RunsOut { at, .. }) if at <= now_seconds => Some("out now".to_owned()),
        Some(Verdict::RunsOut { at, .. }) => Some(format!(
            "out {}",
            cagents_ui_accounts::forecast::approximate_moment(at, now_seconds)
        )),
        Some(Verdict::MayRunOut { .. }) => Some("may run out".to_owned()),
        Some(Verdict::Exhausted { .. }) => Some("out now".to_owned()),
        _ if window.used >= 1.0 && !dim => Some("out now".to_owned()),
        // A forecast that has it last until its reset even at its fastest
        // pace needs no warning. An idle one makes no such promise.
        Some(Verdict::LastsUntilReset { .. }) => None,
        _ if low => Some("low".to_owned()),
        _ => None,
    };
    let running_low = warning.as_deref() == Some("low");
    let end: Element<'a, Message> = match warning {
        Some(when) => {
            let words = match countdown.as_ref().filter(|_| !narrow) {
                Some(countdown) => format!("{when} · {countdown}"),
                None => when,
            };
            widget::row::with_children(vec![
                widget::icon(Icon::Warning.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                        iced::widget::svg::Style {
                            color: Some(design::warning_color(theme)),
                        }
                    })))
                    .into(),
                design::caption(words)
                    .wrapping(cosmic::iced::widget::text::Wrapping::None)
                    .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into()
        }
        None => design::caption(countdown.unwrap_or_default())
            .class(cosmic::theme::Text::Custom(design::faint_text))
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
    };
    // The bar keeps the accent however low it runs: the glyph and its words
    // above say when that matters, which a coloured fill cannot. Old
    // figures are drawn faint.
    let tone = design::Tone::Themed(if dim {
        design::faint_color
    } else {
        design::accent_color
    });
    let shown: Element<'a, Message> = widget::column::with_children(vec![
        widget::row::with_children(vec![
            titled(percent.into()),
            iced::widget::Space::new().width(Length::Fill).into(),
            end,
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into(),
        crate::ui_controls::budget_bar(figure.fraction, tone),
    ])
    .spacing(space::XS + space::XXS)
    .width(Length::Fill)
    .into();
    // What the pointer reads in the tooltip, a screen reader hears at once.
    let reset = reset_line(window, now);
    let verdict = forecast.and_then(|forecast| forecast::verdict_words(forecast, now_seconds));
    let label = [
        Some(format!(
            "{}: {}",
            title.unwrap_or(&window.label),
            figure.text
        )),
        running_low.then(|| "Running low".to_owned()),
        reset.clone(),
        verdict
            .as_ref()
            .filter(|_| {
                matches!(
                    forecast.map(|forecast| forecast.verdict),
                    Some(Verdict::RunsOut { .. } | Verdict::MayRunOut { .. })
                )
            })
            .map(|words| words.detail.clone()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(". ");
    let tip = match (verdict, reset) {
        (Some(verdict), Some(reset)) => format!("{reset}\n{}", verdict.detail),
        (Some(verdict), None) => verdict.detail,
        (None, Some(reset)) => reset,
        (None, None) => window.label.clone(),
    };
    crate::interaction::tooltip(crate::ui_controls::labelled(shown, label), tip)
}

/// What an account has in extra usage, as a cell.
fn credits_cell<'a>(
    snapshot: Option<&UsageSnapshot>,
    title: Option<&'a str>,
) -> Element<'a, Message> {
    let summary = snapshot
        .and_then(|snapshot| snapshot.credits.as_ref())
        .map(|credits| {
            let summary = design::caption(credits.summary())
                .wrapping(cosmic::iced::widget::text::Wrapping::None);
            // Extra usage that is off is the usual case, and is read past
            // like the dash of an empty cell.
            if credits.enabled || credits.unlimited {
                summary.class(cosmic::theme::Text::Default).into()
            } else {
                summary.into()
            }
        })
        .unwrap_or_else(dash);
    match title {
        Some(title) => widget::row::with_children(vec![design::caption(title).into(), summary])
            .spacing(space::S)
            .into(),
        None => summary,
    }
}

fn row<'a>(
    app: &'a Cagents,
    account: &'a AccountState,
    layout: &Layout,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
    choice: Option<crate::ui_controls::Choice>,
    suggestion: Option<&'a forecast::NextUp>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    let now = state.now_ms;
    let mode = app.settings.account_usage_display;
    let snapshot = figures(account);
    let problem = problem(state, account, now);
    // A failed check whose figures' place offers Try again needs no second
    // one beside its reason.
    let retry_offered = problem
        .as_ref()
        .is_some_and(|problem| matches!(problem.remedy, Some(("Try again", _))));
    let dim = stale(account, now);
    let forecast = state.forecasts.accounts.get(&account.id);
    let pools = model_pools_of(account);
    let leading: Element<'a, Message> = match choice {
        Some(choice) => {
            let name = state.display_name(account);
            let usable = state.login_conflict(account).is_none() && !account.account.is_brokered();
            let radio = crate::ui_controls::choice_radio(
                choice,
                format!("Start new chats on {name}"),
                usable.then(|| Message::AccountUi(Action::SetDefault(account.id.clone()))),
            );
            match choice {
                crate::ui_controls::Choice::InUse => crate::interaction::tooltip(
                    radio,
                    "Automatic is starting new chats here. When it runs out, they move to another account.",
                ),
                _ => radio,
            }
        }
        None => iced::widget::Space::new().into(),
    };
    // Each column's meter, titled where the row has no heading above it.
    let meters = |titled: bool| -> Vec<(f32, Element<'a, Message>)> {
        layout
            .columns
            .iter()
            .map(|column| {
                let title = titled.then(|| column.title());
                let cell = match column {
                    // A model pool's figures are on lines of their own.
                    _ if !pools.is_empty() => iced::widget::Space::new().into(),
                    Column::Credits => credits_cell(snapshot, title),
                    column => meter(
                        snapshot.and_then(|snapshot| {
                            window_of(snapshot, column.kind().expect("a meter has a window"))
                        }),
                        forecast.and_then(|forecast| match column {
                            Column::Session => forecast.session.as_ref(),
                            Column::Weekly => forecast.weekly.as_ref(),
                            _ => None,
                        }),
                        title,
                        now,
                        mode,
                        Some(account),
                        dim,
                        layout.tight_meters(),
                    ),
                };
                (column.width(layout.meter), cell)
            })
            .collect()
    };
    let account_cell = account_cell(app, account, project);
    let actions = actions(app, account, project, None);
    let mut lines: Vec<Element<'a, Message>> = Vec::new();
    let has_problem = problem.is_some();
    if layout.stacked {
        lines.push(line(
            leading,
            account_cell,
            Vec::new(),
            actions,
            ACTIONS_WIDTH,
            ROW_HEIGHT,
        ));
        let below: Element<'a, Message> = match problem {
            Some(problem) => problem_cell(problem),
            None if pools.is_empty() => widget::column::with_children(
                meters(true)
                    .into_iter()
                    .map(|(_, cell)| cell)
                    .collect::<Vec<_>>(),
            )
            .spacing(space::S)
            .into(),
            None => iced::widget::Space::new().into(),
        };
        if has_problem || pools.is_empty() {
            lines.push(beneath(below));
        }
    } else {
        let cells = match problem {
            Some(problem) => vec![(layout.meters_width(), problem_cell(problem))],
            None => meters(false),
        };
        lines.push(line(
            leading,
            account_cell,
            cells,
            actions,
            ACTIONS_WIDTH,
            ROW_HEIGHT,
        ));
    }
    // A model pool's allowances, each on a line of its own under the
    // account, in the session and week columns.
    if !has_problem && let Some(snapshot) = snapshot {
        for pool in &pools {
            let session = meter(
                pool_window(snapshot, pool, true),
                None,
                layout.stacked.then_some("Session"),
                now,
                mode,
                Some(account),
                dim,
                layout.tight_meters(),
            );
            let week = meter(
                pool_window(snapshot, pool, false),
                None,
                layout.stacked.then_some("Week"),
                now,
                mode,
                Some(account),
                dim,
                layout.tight_meters(),
            );
            let name: Element<'a, Message> =
                crate::ui_controls::fade_text((*pool).to_owned()).into();
            if layout.stacked {
                lines.push(beneath(
                    widget::column::with_children(vec![name, session, week])
                        .spacing(space::S)
                        .into(),
                ));
            } else {
                let mut session = Some(session);
                let mut week = Some(week);
                let cells = layout
                    .columns
                    .iter()
                    .map(|column| {
                        let cell = match column {
                            Column::Session => session.take(),
                            Column::Weekly => week.take(),
                            _ => None,
                        };
                        (
                            column.width(layout.meter),
                            cell.unwrap_or_else(|| iced::widget::Space::new().into()),
                        )
                    })
                    .collect();
                lines.push(line(
                    iced::widget::Space::new().into(),
                    name,
                    cells,
                    iced::widget::Space::new().into(),
                    ACTIONS_WIDTH,
                    POOL_ROW_HEIGHT,
                ));
            }
        }
    }
    // What the row has to say beyond its figures goes beneath it, in line
    // with the account's name, so it reads as part of this row.
    if let Some(next) = suggestion
        && let Some(alternative) = state.account(&next.account)
    {
        let words = crate::interaction::tooltip(
            design::caption(format!(
                "{} has more to spare",
                state.display_name(alternative)
            ))
            .wrapping(cosmic::iced::widget::text::Wrapping::None),
            next.caption(state.forecasts.accounts.get(&next.account)),
        );
        lines.push(beneath(
            widget::row::with_children(vec![
                words,
                crate::ui_controls::button::quiet("Switch")
                    .name(format!(
                        "Start new chats on {}",
                        state.display_name(alternative)
                    ))
                    .on_press(Message::AccountUi(Action::SetDefault(next.account.clone())))
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
        ));
    }
    // A missing CLI is explained once, for the whole group.
    if state.installed.get(&account.account.provider) != Some(&false)
        && let Some(caption) = failure_caption(account, now)
    {
        let failure = account.usage().failure.clone().unwrap_or_default();
        let caption = crate::interaction::tooltip(
            design::caption(caption)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .width(Length::Fill),
            format!("Last check failed: {failure}"),
        );
        // Where the figures' place doesn't already offer it, a failed check
        // that isn't being retried offers Try again beside its reason. It is
        // retried by itself meanwhile, backing off.
        let refreshing = account.schedule().in_flight(now) || account.queued.is_some();
        lines.push(beneath(if retry_offered || refreshing {
            caption
        } else {
            widget::row::with_children(vec![caption, super::retry_failed_check(account, now)])
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into()
        }));
    }
    if let Some(resets) = app.usage_reset_controls(account) {
        lines.push(beneath(resets.on_surface("accounts").view()));
    }
    widget::column::with_children(lines)
        .width(Length::Fill)
        .into()
}

/// What a failed check of `account` says beneath its row, in one short
/// line: what failed, whether the figures shown are the last ones, and
/// while a check runs, that it does. Try again, in the figures' place or
/// beside this line, is the way to ask again, so the line does not name it.
fn failure_caption(account: &AccountState, now: Millis) -> Option<String> {
    let failure = account.usage().failure.as_ref()?;
    // Remote transport diagnostics can be longer than the probe's own fixed
    // summaries. Bound the always-visible line to one a reader takes in at a
    // glance; its tooltip carries the diagnostic in full.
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
    let refreshing = account.schedule().in_flight(now) || account.queued.is_some();
    let snapshot = figures(account);
    let has_figures = snapshot.is_some();
    // Where the figures' place already says "Couldn't check usage", the
    // line beneath gives only the reason.
    let mut parts = vec![if has_figures || refreshing {
        format!("Check failed: {detail}")
    } else {
        let mut first = detail.chars();
        first
            .next()
            .map(|c| c.to_uppercase().chain(first).collect())
            .unwrap_or_default()
    }];
    if let Some(snapshot) = snapshot {
        parts.push(
            match crate::ui_controls::recorded_ms(snapshot.observed_at) {
                Some(observed) => {
                    let ago = crate::ui_controls::Calendar::at_unix_ms(now)
                        .recent(observed)
                        .in_sentence();
                    let when = ago.strip_prefix("on ").unwrap_or(&ago);
                    format!("showing figures from {when}")
                }
                None => "showing the last figures".to_owned(),
            },
        );
    }
    if refreshing {
        parts.push("checking again…".to_owned());
    }
    Some(parts.join(" · "))
}

/// `content` beneath a row's first line, in line with its name.
fn beneath<'a>(content: Element<'a, Message>) -> Element<'a, Message> {
    widget::container(content)
        .padding(Padding {
            top: 0.0,
            right: ROW_INSET + space::XS,
            bottom: space::M,
            left: NAME_INSET,
        })
        .width(Length::Fill)
        .into()
}

/// A chip beside an account's name saying the selected project starts its
/// new chats on it, whatever the provider's own choice is.
fn project_chip<'a>(project: &'a str) -> Element<'a, Message> {
    let chip = widget::container(
        widget::row::with_children(vec![
            widget::icon(Icon::Folder.handle())
                .size(design::COMPACT_ICON_SIZE)
                .into(),
            design::caption(project)
                .class(cosmic::theme::Text::Default)
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center),
    )
    .padding([1.0, space::XS + space::XXS])
    .class(cosmic::theme::Container::custom(|theme| {
        let color = design::accent_color(theme);
        let wash = design::accent_wash(theme);
        let ink = design::tone_text_color_on_wash(theme, color, 0.18);
        widget::container::Style {
            background: Some(iced::Background::Color(wash)),
            text_color: Some(ink),
            icon_color: Some(ink),
            border: iced::Border {
                radius: design::RADIUS_XS.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }));
    crate::interaction::tooltip(
        crate::ui_controls::labelled(chip, format!("Used for {project}")),
        format!("New chats in {project} start on this account"),
    )
}

fn account_cell<'a>(
    app: &'a Cagents,
    account: &'a AccountState,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    let now = state.now_ms;
    // A login whose records disagree is listed by the address it reports,
    // and the other one beneath it.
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
    let mut marks: Vec<Element<'a, Message>> = Vec::new();
    if renaming.is_none()
        && let Some((_, name, repository)) = project
        && state
            .registry
            .is_project_default(repository, &account.account)
    {
        marks.push(project_chip(name));
    }
    let email = account.email(&state.registry);
    let mut subtitle: Vec<String> = Vec::new();
    if account.account.is_brokered() {
        // Its name already carries its address.
        subtitle.push(format!(
            "Kept by {}, which picks the login to use",
            probe::cli_name(account.account.provider)
        ));
    } else if let Some(LoginConflict::Changed { now, .. }) = state.login_conflict(account) {
        subtitle.push(format!("Now signed in as {}", state.display_address(&now)));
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
    // The plan is the one thing the row's figures leave out: it is why one
    // account's percent goes further than another's.
    if let Some(plan) = account.plan() {
        subtitle.push(short_plan(account.account.provider, &plan).to_owned());
    }
    // Figures are read again on a schedule rather than streamed, so the row
    // says, quietly, how old they are. Old ones are drawn faint as well; a
    // failed check says so beneath the row instead.
    if account.usage().failure.is_none()
        && let Some(observed) = figures(account)
            .and_then(|snapshot| crate::ui_controls::recorded_ms(snapshot.observed_at))
    {
        let ago = crate::ui_controls::Calendar::at_unix_ms(now)
            .recent(observed)
            .in_sentence();
        subtitle.push(format!("Updated {ago}"));
    }
    // Where the login lives matters when managing it, not when reading the
    // row, so the name says it on demand: which login the provider's CLI
    // uses outside cagents, or which home was linked.
    let origin = if account.account.is_system() {
        let own = format!("{}'s own login", probe::cli_name(account.account.provider));
        // An unnamed system login is already named for where it lives.
        (row_name != own).then_some(own)
    } else {
        account
            .account
            .is_linked()
            .then(|| account.account.resolved_home())
            .flatten()
            .map(|home| {
                format!(
                    "Linked home: {}",
                    state.address_display.path(&home.to_string_lossy())
                )
            })
    };
    if renaming.is_some() {
        subtitle =
            vec!["Enter to save, Escape to cancel. Leave empty for the default name.".into()];
    }
    let name = match origin.filter(|_| renaming.is_none()) {
        Some(origin) => crate::interaction::tooltip(name, origin),
        None => name,
    };
    // The marks stay beside the name, and a long name fades where they
    // begin rather than pushing them under the row's figures.
    let title = if marks.is_empty() {
        name
    } else {
        crate::ui_controls::trailing(
            name,
            widget::row::with_children(marks)
                .spacing(space::S)
                .align_y(Alignment::Center),
            space::S,
        )
    };
    let mut lines: Vec<Element<'a, Message>> = vec![title];
    if !subtitle.is_empty() {
        lines.push(crate::ui_controls::FadeText::caption(subtitle.join(" · ")).into());
    }
    widget::column::with_children(lines)
        .spacing(1)
        .width(Length::Fill)
        .into()
}

/// The accounts of providers that report no usage, one line each: there
/// are no figures to put under a heading.
fn unreported_list<'a>(
    app: &'a Cagents,
    providers: &[Provider],
    layout: &Layout,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
) -> Option<Element<'a, Message>> {
    let state = &app.account_ui;
    let now = state.now_ms;
    let lines: Vec<Element<'a, Message>> = providers
        .iter()
        .flat_map(|provider| {
            let accounts = rows(state, *provider, state.table.sort);
            let several = accounts.len() > 1;
            accounts.into_iter().map(move |account| {
                let provider = account.account.provider;
                let name = if several {
                    format!("{} · {}", provider.label(), state.display_name(account))
                } else {
                    provider.label().to_owned()
                };
                let state_words: Element<'a, Message> = match problem(state, account, now) {
                    Some(problem) => problem_cell(problem),
                    None => crate::interaction::tooltip(
                        design::caption("Usage not reported")
                            .wrapping(cosmic::iced::widget::text::Wrapping::None),
                        format!(
                            "{} has usage limits but doesn't report them, so cagents can't show how much is left.",
                            provider.label()
                        ),
                    ),
                };
                let words: Element<'a, Message> = if layout.stacked {
                    widget::column::with_children(vec![
                        crate::ui_controls::fade_text(name).into(),
                        state_words,
                    ])
                    .spacing(1)
                    .into()
                } else {
                    widget::row::with_children(vec![
                        design::body(name)
                            .wrapping(cosmic::iced::widget::text::Wrapping::None)
                            .into(),
                        state_words,
                    ])
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into()
                };
                line(
                    widget::icon(crate::ui_controls::provider_icon(provider))
                        .size(design::ROW_ICON_SIZE)
                        .into(),
                    words,
                    Vec::new(),
                    actions(app, account, project, Some(provider)),
                    ACTIONS_WIDTH,
                    AUTOMATIC_ROW_HEIGHT,
                )
            })
        })
        .collect();
    (!lines.is_empty()).then(|| card(lines))
}

/// How tall a provider's pooled chart is, axis labels included.
const POOL_CHART_HEIGHT: f32 = 184.0;

/// What a provider's accounts have left this week together, how fast it
/// drains and what runs out first, and the chart of both: shown above the
/// accounts while the heading's history control is on.
fn pool_summary<'a>(app: &'a Cagents, provider: Provider) -> Option<Element<'a, Message>> {
    let state = &app.account_ui;
    let forecast = state.forecasts.providers.get(&provider)?;
    let pool = &forecast.pool;
    let now = unix_seconds(state.now_ms) as u64;
    let figure = usage_figure(1.0 - pool.left as f32, app.settings.account_usage_display);
    let outlook = forecast::pool_outlook(forecast, now, |id| {
        state.account(id).map(|account| state.name(account, false))
    });
    let mut headline: Vec<Element<'a, Message>> = vec![
        design::heading(figure.text)
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
    ];
    let mut words: Vec<String> = Vec::new();
    if let Some(pace) = outlook.as_ref().and_then(|outlook| outlook.pace.clone()) {
        words.push(pace);
    }
    if pool.unmeasured > 0 {
        words.push(format!("{} not measured", pool.unmeasured));
    }
    if !words.is_empty() {
        headline.push(crate::ui_controls::FadeText::caption(words.join(" · ")).into());
    }
    headline.push(iced::widget::Space::new().width(Length::Fill).into());
    // Older readings may fall within the other range, so the choice stays
    // wherever there are any.
    if forecast.chart.is_some() || forecast.latest_reading.is_some() {
        headline.push(chart_range(state.table.range));
    }
    let mut parts: Vec<Element<'a, Message>> = vec![
        widget::row::with_children(headline)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
    ];
    // What runs out first, where it warns; a verdict that all is well is
    // what the chart already shows.
    if let Some(verdict) = outlook
        .filter(|outlook| outlook.warning)
        .and_then(|outlook| outlook.verdict)
    {
        parts.push(
            widget::row::with_children(vec![
                widget::icon(Icon::Warning.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                        iced::widget::svg::Style {
                            color: Some(design::warning_color(theme)),
                        }
                    })))
                    .into(),
                design::caption(verdict)
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center)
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
            .padding([space::M, space::L])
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

/// Whether `account`'s figures may no longer hold as of `now`: its last
/// check failed, or its reading is old or from before a reset.
fn stale(account: &AccountState, now: Millis) -> bool {
    account.usage().failure.is_some()
        || figures(account).is_some_and(|snapshot| is_stale(snapshot, now))
}

fn actions<'a>(
    app: &'a Cagents,
    account: &'a AccountState,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
    turn_off: Option<Provider>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    // A removal under way takes the menu's place: there is nothing more to
    // do with the account meanwhile.
    if state.removing.contains(&account.id) {
        let spinner = widget::container(crate::ui_controls::activity_spinner(
            f32::from(design::COMPACT_ICON_SIZE + 2),
            design::muted_color,
        ))
        .center_x(design::COMPACT_CONTROL_SIZE)
        .center_y(design::COMPACT_CONTROL_SIZE);
        return crate::interaction::tooltip(
            crate::ui_controls::labelled(spinner, "Removing…"),
            "Removing…",
        );
    }
    // Omp names, signs in to and forgets its accounts itself, which leaves
    // nothing to do with one here. Its figures, like every account's, keep
    // themselves current.
    if account.account.is_brokered() {
        return iced::widget::Space::new()
            .width(design::COMPACT_CONTROL_SIZE)
            .into();
    }
    let open = state.table.menu.as_ref() == Some(&account.id);
    crate::ui_controls::popover(
        crate::ui_controls::icon_button(Icon::More, "Account actions")
            .compact()
            .id(menu_id(&account.id))
            .on_press(Message::AccountUi(Action::Menu(Some(account.id.clone())))),
        open.then(|| menu(app, account, project, turn_off)),
        widget::popover::Position::Bottom,
        crate::ui_controls::Close::new(
            Message::AccountUi(Action::Menu(None)),
            menu_id(&account.id),
            |opener| Message::AccountUi(Action::Escape(opener)),
        ),
    )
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
    turn_off: Option<Provider>,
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
        // The menu's sections: where new chats start, the account itself,
        // and leaving it.
        let mut choose: Vec<Element<'a, Message>> = Vec::new();
        let mut manage: Vec<Element<'a, Message>> = Vec::new();
        let mut leave: Vec<Element<'a, Message>> = Vec::new();
        // While cagents chooses the account, the one it starts on can still
        // be chosen, to stay on it.
        let chosen_default = state.registry.is_default(&account.account)
            && !state.registry.automatic(account.account.provider);
        if state.login_conflict(account).is_none() && !chosen_default {
            choose.push(
                // Not a check mark, which would read as already chosen.
                crate::ui_controls::popover_item(
                    Icon::Chat,
                    "Use for new chats",
                    if binds_shells {
                        "And for new shell terminals"
                    } else {
                        ""
                    },
                    action(Action::SetDefault(id.clone())),
                )
                .into(),
            );
        }
        if let Some((project, name, repository)) = project {
            if state
                .registry
                .is_project_default(repository, &account.account)
            {
                choose.push(
                    crate::ui_controls::popover_item(
                        Icon::Clear,
                        format!("Stop using for {name}"),
                        "Its new chats start where everyone else's do",
                        action(Action::ClearProjectDefault(
                            project,
                            account.account.provider,
                        )),
                    )
                    .into(),
                );
            } else if state.login_conflict(account).is_none() {
                choose.push(
                    crate::ui_controls::popover_item(
                        Icon::Folder,
                        format!("Use for {name} only"),
                        if binds_shells {
                            "New chats and shells in every worktree of this project"
                        } else {
                            "New chats in every worktree of this project"
                        },
                        action(Action::SetProjectDefault(project, id.clone())),
                    )
                    .into(),
                );
            }
        }
        if let Some(accept) = state.reported_login_action(account) {
            choose.push(
                crate::ui_controls::button::secondary(state.reported_login_label(account))
                    .on_press(action(accept))
                    .into(),
            );
        }
        manage.push(
            crate::ui_controls::popover_item(
                Icon::Changes,
                "Rename",
                "",
                action(Action::Rename(id.clone())),
            )
            .into(),
        );
        manage.push(
            crate::ui_controls::popover_item(
                Icon::Terminal,
                "Sign in again",
                "Run the provider's login in a terminal",
                action(Action::SignIn(id.clone())),
            )
            .into(),
        );
        if account.account.provider == Provider::Codex && !crate::device::is_remote() {
            manage.push(
                crate::ui_controls::popover_item(
                    Icon::Terminal,
                    "Sign in again with a code",
                    "Without a local browser callback",
                    action(Action::SignInWithCode(id.clone())),
                )
                .into(),
            );
        }
        if account.account.registry_key().is_some() {
            // Antigravity's homes are kept where they are, so a duplicate is
            // forgotten rather than archived.
            if account.account.provider != Provider::Antigravity
                && let Some(retained) = state.duplicate_to_keep(account)
            {
                leave.push(
                    crate::ui_controls::popover_item(
                        Icon::Folder,
                        "Archive duplicate",
                        format!("Keep {}. Preserve this home's login, files and saved sessions. Link its home to restore it.", state.display_name(retained)),
                        action(Action::ArchiveDuplicate(id.clone())),
                    )
                    .into(),
                );
            }
            leave.push(
                crate::ui_controls::popover_item(
                    Icon::Minus,
                    if account.account.can_forget() {
                        format!("{}…", forget_label(&account.account))
                    } else {
                        "Removal unavailable".to_owned()
                    },
                    if account.account.can_forget() {
                        String::new()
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
        if let Some(provider) = turn_off {
            leave.push(turn_off_item(provider));
        }
        let mut items: Vec<Element<'a, Message>> = Vec::new();
        for section in [choose, manage, leave] {
            if section.is_empty() {
                continue;
            }
            if !items.is_empty() {
                items.push(
                    widget::container(widget::divider::horizontal::light())
                        .padding([space::XS, space::S])
                        .into(),
                );
            }
            items.extend(section);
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

/// Room for a pending sign-in's Use code and Dismiss.
const LOGIN_ACTIONS_WIDTH: f32 = 120.0;

fn login_row<'a>(login: &'a Login) -> Element<'a, Message> {
    let phase = login_caption(login);
    let glyph: Element<'a, Message> = if matches!(
        login.phase,
        LoginPhase::CallbackBlocked | LoginPhase::CodeStarted | LoginPhase::DiscardFailed
    ) {
        widget::icon(Icon::Warning.handle())
            .size(design::ROW_ICON_SIZE)
            .into()
    } else {
        crate::ui_controls::activity_spinner(f32::from(design::ROW_ICON_SIZE), design::accent_color)
    };
    let account = widget::column::with_children(vec![
        design::body(format!("New {} account", login.provider.label())).into(),
        crate::interaction::tooltip(crate::ui_controls::FadeText::caption(phase), phase),
    ])
    .spacing(1)
    .width(Length::Fill)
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
    line(
        glyph,
        account,
        Vec::new(),
        action,
        LOGIN_ACTIONS_WIDTH,
        ROW_HEIGHT,
    )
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
    fn a_narrowing_list_drops_the_least_useful_columns_then_stacks() {
        let wide = layout(1_400.0);
        assert_eq!(wide.columns, Column::ORDER.to_vec());
        assert_eq!(wide.meter, METER_WIDTH);
        assert!(!wide.stacked && !wide.compact_toolbar && !wide.tight_meters());

        let mut previous = wide.columns.len();
        let mut dropped = Vec::new();
        for width in (300..1_400).rev().step_by(10) {
            let width = width as f32;
            let layout = layout(width);
            assert!(layout.columns.len() <= previous, "{width}");
            previous = layout.columns.len();
            for column in Column::ORDER {
                if !layout.columns.contains(&column) && !dropped.contains(&column) {
                    dropped.push(column);
                }
            }
            // Never a row with no room for the account's name: its figures
            // move under it instead.
            if !layout.stacked {
                let fixed = 2.0 * ROW_INSET
                    + LEADING_WIDTH
                    + ACTIONS_WIDTH
                    + layout.meters_width()
                    + 3.0 * COLUMN_SPACING;
                assert!(
                    width - 2.0 * GUTTER - fixed >= ACCOUNT_MIN_WIDTH - 0.01,
                    "{width}: {layout:?}"
                );
            }
        }
        assert_eq!(dropped, Column::DROP_ORDER.to_vec());
        // The session and week stay, on narrower meters, before they stack.
        let narrow = layout(640.0);
        assert_eq!(narrow.columns, [Column::Session, Column::Weekly]);
        assert_eq!(narrow.meter, NARROW_METER_WIDTH);
        assert!(!narrow.stacked);
        // A narrower meter has no room for when its window resets beside when
        // it runs out.
        assert!(narrow.tight_meters());
        let stacked = layout(520.0);
        assert_eq!(stacked.columns, [Column::Session, Column::Weekly]);
        assert!(stacked.stacked && !stacked.compact_toolbar);
        assert!(layout(400.0).compact_toolbar);
    }

    #[test]
    fn providers_that_report_no_usage_share_one_compact_list() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let muse = Account::system(Provider::Muse).id();
        let now = app.account_ui.now_ms;
        let account = app
            .account_ui
            .account_mut(&muse)
            .expect("Muse's own login is tracked");
        account.usage_for_test().present = true;
        let mut snapshot = UsageSnapshot::state(UsageStatus::Ok, "", now);
        snapshot.detail = None;
        account.usage_for_test().snapshot = Some(snapshot);
        let (providers, _) = table_layout(&app.account_ui, 1_200.0);
        assert!(providers.contains(&Provider::Muse), "{providers:?}");
        let texts = rendered_texts(table(&app, 1_200.0), 1_200.0);
        // Listed once, with no heading of its own over nothing to title.
        assert_eq!(
            texts
                .iter()
                .filter(|text| *text == Provider::Muse.label())
                .count(),
            1,
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "Usage not reported"),
            "{texts:?}"
        );
    }

    #[test]
    fn model_pools_are_lines_of_their_own_in_the_session_and_week_columns() {
        let mut agy = account_with(Provider::Antigravity, 1, Some((0.86, 500)));
        let snapshot = agy.usage_for_test().snapshot.as_mut().unwrap();
        let pooled = |pool: &str, period: &str, used: f32, span: u64| UsageWindow {
            key: format!("agy:{pool}:{period}"),
            kind: account::WindowKind::Scoped,
            label: format!("{pool} · {period}"),
            used,
            resets_at: None,
            span_secs: Some(span),
            binding: false,
        };
        snapshot.windows = vec![
            pooled("Gemini Models", "5-hour", 0.35, 5 * 3_600),
            pooled("Gemini Models", "Weekly", 0.19, 7 * 86_400),
            pooled("Claude and GPT models", "5-hour", 0.86, 5 * 3_600),
        ];
        snapshot.status = UsageStatus::Warning;
        let state = State {
            accounts: vec![agy],
            ..State::default()
        };
        let account = &state.accounts[0];
        assert_eq!(
            model_pools_of(account),
            ["Gemini Models", "Claude and GPT models"]
        );
        let snapshot = figures(account).unwrap();
        let used = |pool, session| pool_window(snapshot, pool, session).map(|window| window.used);
        assert_eq!(used("Gemini Models", true), Some(0.35));
        assert_eq!(used("Gemini Models", false), Some(0.19));
        assert_eq!(used("Claude and GPT models", true), Some(0.86));
        assert_eq!(used("Claude and GPT models", false), None);
        // No "Model week" column of a pool's figures: they are the pools'
        // own, under their names.
        assert_eq!(
            shown_columns(&state, &[Provider::Antigravity]),
            [Column::Session, Column::Weekly]
        );
        // A warning from the other pool is not Gemini's.
        let gemini = &snapshot.windows[0];
        assert_eq!(account.usage_tone(gemini, 1_000), ChipTone::Current);
        let tight = &snapshot.windows[2];
        assert_eq!(account.usage_tone(tight, 1_000), ChipTone::Low);
    }

    #[test]
    fn a_provider_warning_tones_only_the_window_it_leads_with() {
        let resets_at = unix_seconds(1_000) + 3_600;
        let mut account = account_with(Provider::Codex, 1, Some((0.95, resets_at)));
        {
            let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
            snapshot.status = UsageStatus::Warning;
            snapshot.windows.push(UsageWindow {
                key: "week".into(),
                kind: account::WindowKind::Weekly,
                label: "Week".into(),
                used: 0.2,
                resets_at: Some(resets_at + 86_400),
                span_secs: None,
                binding: false,
            });
        }
        let snapshot = figures(&account).unwrap();
        let (session, week) = (&snapshot.windows[0], &snapshot.windows[1]);
        assert_ne!(account.usage_tone(session, 1_000), ChipTone::Current);
        // 80% of the week left is not running low because the session is.
        assert_eq!(account.usage_tone(week, 1_000), ChipTone::Current);

        // Without a forecast, the session says it is low in words beside a
        // glyph, not in its bar's colour; the week says nothing of the kind.
        let label = |window| {
            accessible(
                meter(
                    Some(window),
                    None,
                    None,
                    1_000,
                    AccountUsageDisplay::Left,
                    Some(&account),
                    false,
                    false,
                ),
                iced::Size::new(240.0, 60.0),
            )
            .into_iter()
            .map(|(label, _, _)| label)
            .collect::<Vec<_>>()
            .join("\n")
        };
        assert!(label(session).contains("Running low"), "{}", label(session));
        assert!(!label(week).contains("Running low"), "{}", label(week));

        // A warning a model's own allowance explains is not the session's.
        let mut account = account_with(Provider::Claude, 2, Some((0.1, resets_at)));
        {
            let snapshot = account.usage_for_test().snapshot.as_mut().unwrap();
            snapshot.status = UsageStatus::Warning;
            snapshot.windows.push(UsageWindow {
                key: "model-week".into(),
                kind: account::WindowKind::Scoped,
                label: "Model week".into(),
                used: 0.8,
                resets_at: Some(resets_at + 86_400),
                span_secs: None,
                binding: false,
            });
        }
        let snapshot = figures(&account).unwrap();
        assert_eq!(
            account.usage_tone(&snapshot.windows[0], 1_000),
            ChipTone::Current
        );
        assert_eq!(
            account.usage_tone(&snapshot.windows[1], 1_000),
            ChipTone::Low
        );
    }

    #[test]
    fn columns_no_listed_account_reports_are_left_out() {
        let mut weekly = account_with(Provider::Claude, 1, Some((0.4, 500)));
        weekly.usage_for_test().snapshot.as_mut().unwrap().windows[0].kind =
            account::WindowKind::Weekly;
        let mut state = State {
            accounts: vec![account_with(Provider::Codex, 2, None)],
            ..State::default()
        };
        let providers = [Provider::Claude, Provider::Codex];
        // With no figures anywhere, the session and week keep their room
        // for what each row says in their place.
        assert_eq!(
            shown_columns(&state, &providers),
            [Column::Session, Column::Weekly]
        );
        state.accounts.insert(0, weekly);
        // No session, model window or extra usage anywhere.
        assert_eq!(shown_columns(&state, &providers), [Column::Weekly]);
        // One account starting a session window brings the column back for
        // every group.
        state
            .accounts
            .push(account_with(Provider::Codex, 3, Some((0.1, 900))));
        assert_eq!(
            shown_columns(&state, &providers),
            [Column::Session, Column::Weekly]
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

    #[test]
    fn failed_system_rows_keep_their_reason_and_retry_at_every_width() {
        for provider in [Provider::Claude, Provider::Codex] {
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

                let size = iced::Size::new(width, 600.0);
                let nodes = accessible(table(&app, width), size);
                let labels = nodes
                    .iter()
                    .map(|(label, _, _)| label.as_str())
                    .collect::<Vec<_>>();
                assert!(labels.contains(&"Other account"), "{provider:?} {width}");
                // Both listed rows keep the choice, the system login chosen.
                assert_eq!(
                    labels
                        .iter()
                        .filter(|label| label.starts_with("Start new chats on "))
                        .count(),
                    2,
                    "{provider:?} {width}: {labels:?}"
                );
                // Every width says that the check failed, in the figures'
                // place, and why beneath the row, without saying it twice.
                for expected in [
                    "Couldn't check usage",
                    "The provider returned no usable quota",
                ] {
                    assert!(
                        labels.contains(&expected),
                        "{provider:?} {width}: {expected}: {labels:?}"
                    );
                }
                // "Try again" is the row's one way to retry, and there is
                // no refresh control at all.
                assert!(
                    !labels.contains(&"Check now"),
                    "{provider:?} {width}: {labels:?}"
                );
                {
                    let label = "Try again";
                    let (_, bounds, enabled) = nodes
                        .iter()
                        .find(|(name, _, _)| name == label)
                        .unwrap_or_else(|| panic!("{provider:?} {width}: {label}: {labels:?}"));
                    assert!(enabled, "{provider:?} {width}: {label}");
                    assert!(
                        bounds.x.is_finite()
                            && bounds.y.is_finite()
                            && bounds.x >= 0.0
                            && bounds.x + bounds.width <= width + 0.1
                            && bounds.y >= 0.0
                            && bounds.y + bounds.height <= 600.0,
                        "{provider:?} {width}: {label}'s whole target stays inside the pane"
                    );
                    let messages = press(table(&app, width), size, label);
                    assert!(
                        matches!(messages.as_slice(), [Message::AccountUi(Action::Refresh(actual))] if actual == &id),
                        "{provider:?} {width}: {label} retries the original account"
                    );
                }
            }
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
                    account_cell(&app, account, None),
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
        app.account_ui.now_ms = snapshot.observed_at;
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
                    AccountUsageDisplay::Left => ("60%", "40% used"),
                    AccountUsageDisplay::Used => ("40% used", "60%"),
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
            texts.iter().any(|(text, _)| text == "60%")
                && !texts.iter().any(|(text, _)| text == "Available")
                && !texts
                    .iter()
                    .any(|(text, _)| text.starts_with("Check failed:"))
        }));
        let failure = "Codex did not answer within 30 seconds";
        probe(&mut app, &id, Outcome::Failed(failure.into()));
        app.account_ui.now_ms = snapshot.observed_at + 2 * 60 * 60 * 1_000;
        assert_eq!(
            app.account_ui
                .account(&id)
                .unwrap()
                .usage()
                .snapshot
                .as_ref(),
            Some(&snapshot)
        );
        let caption = "Check failed: Codex did not answer within 30 seconds · showing figures from 2 hours ago";
        let mut wide_caption_height = None;
        for (index, width) in widths.into_iter().enumerate() {
            let (texts, size, controls) = measure(&app, &id, width);
            assert_eq!(
                controls, healthy[index].2,
                "existing controls stay in child zero"
            );
            assert!(texts.iter().any(|(text, _)| text == "60%"));
            assert!(!texts.iter().any(|(text, _)| text == "Available"));
            assert!(!texts.iter().any(|(text, _)| text == "Check failed"));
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
            // With figures in their place, the reason beside them is where a
            // failed check offers to ask again.
            assert!(
                texts.iter().any(|(text, _)| text == "Try again"),
                "{width}: {texts:?}"
            );
            if index == 0 {
                wide_caption_height = Some(bounds.height);
            }
            if width == 360.0 {
                assert!(
                    bounds.height > wide_caption_height.unwrap(),
                    "narrow reason wraps"
                );
            }
        }
        app.account_ui.now_ms = snapshot.observed_at;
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
            assert!(texts.iter().any(|(text, _)| text == "60%"));
            assert!(
                !texts
                    .iter()
                    .any(|(text, _)| text.starts_with("Check failed:"))
            );
            assert!(!texts.iter().any(|(text, _)| text == "Check failed"));
            assert!(!texts.iter().any(|(text, _)| text == "Available"));
            // Current figures keep themselves so: nothing offers a check,
            // and the row says quietly how old they are.
            assert!(!texts.iter().any(|(text, _)| text == "Try again"));
            assert!(
                texts
                    .iter()
                    .any(|(text, _)| text.ends_with("Updated just now")),
                "{width}: {texts:?}"
            );
        }
        // Long transport diagnostics cannot turn the visible row into an
        // unbounded body. Unicode stays intact, and what the figures are is
        // outside the cap.
        let long_failure = "界🙂é ".repeat(4_000);
        probe(&mut app, &id, Outcome::Failed(long_failure.clone()));
        let state = app.account_ui.account(&id).unwrap();
        assert_eq!(state.usage().failure.as_ref(), Some(&long_failure));
        assert_eq!(state.usage().snapshot.as_ref(), Some(&snapshot));
        // The caption's tooltip carries the whole failure.
        let expected = format!(
            "Check failed: {}… · showing figures from just now",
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
            == "Check failed: Codex could not read usage just now · showing figures from just now"));
        // A first failed check explains the failure without claiming cached figures.
        let unchecked = app.account_ui.add_managed_fixture(Provider::Codex, 1168);
        probe(&mut app, &unchecked, Outcome::Failed(failure.into()));
        let (texts, _, _) = measure(&app, &unchecked, 360.0);
        assert!(
            texts
                .iter()
                .any(|(text, _)| text == "Codex did not answer within 30 seconds")
        );
        assert!(
            !texts
                .iter()
                .any(|(text, _)| text.contains("showing figures") || text.contains("last figures"))
        );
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

    fn row_texts(app: &Cagents, id: &AccountId, width: f32) -> Vec<String> {
        let state = &app.account_ui;
        let account = state.account(id).unwrap();
        let layout = layout_of(width, &shown_columns(state, &[account.account.provider]));
        rendered_texts(
            row(app, account, &layout, None, None, None),
            width.min(MAX_WIDTH) - 2.0 * GUTTER,
        )
    }

    #[test]
    fn the_header_is_a_title_and_a_project_s_account_says_so_in_its_row() {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let id = app.account_ui.add_managed_fixture(Provider::Claude, 201);
        let project = (
            crate::model::ProjectId::new(),
            "Fixture",
            Path::new("/fixture"),
        );
        let state = &app.account_ui;
        let (_, layout) = table_layout(state, 900.0);
        let texts = rendered_texts(toolbar(state, &layout, false), 900.0 - 2.0 * GUTTER);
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
        let row_texts = |app: &Cagents| {
            let state = &app.account_ui;
            let (_, layout) = table_layout(state, 900.0);
            rendered_texts(
                row(
                    app,
                    state.account(&id).unwrap(),
                    &layout,
                    Some(project),
                    None,
                    None,
                ),
                900.0 - 2.0 * GUTTER,
            )
        };
        assert!(!row_texts(&app).contains(&"Fixture".to_owned()));
        let mut registry = app.account_ui.registry.clone();
        registry.set_project_default(
            Path::new("/fixture"),
            &app.account_ui.account(&id).unwrap().account,
        );
        app.account_ui.set_registry(registry);
        let texts = row_texts(&app);
        assert!(texts.contains(&"Fixture".to_owned()), "{texts:?}");
    }

    #[test]
    fn default_account_menus_describe_shell_binding_only_when_supported() {
        let project = (
            crate::model::ProjectId::new(),
            "Fixture",
            Path::new("/fixture"),
        );
        for (provider, shells) in [(Provider::Claude, true), (Provider::Antigravity, false)] {
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let id = app.account_ui.add_managed_fixture(provider, 201);
            let account = app.account_ui.account(&id).unwrap();
            let texts = rendered_texts(menu(&app, account, Some(project), None), 320.0);
            let has = |label: &str| texts.iter().any(|text| text == label);
            assert!(has("Use for new chats"), "{texts:?}");
            assert!(has("Use for Fixture only"), "{texts:?}");
            assert_eq!(has("And for new shell terminals"), shells, "{texts:?}");
            assert!(
                has(if shells {
                    "New chats and shells in every worktree of this project"
                } else {
                    "New chats in every worktree of this project"
                }),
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
            span_secs: Some(if period == "Weekly" {
                7 * 86_400
            } else {
                5 * 3_600
            }),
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
            // Each pool under its own name, with its session and week.
            for text in [
                "Gemini Models",
                "Claude and GPT models",
                "65%",
                "81%",
                "14%",
                "42%",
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
                texts.iter().any(|shown| shown == "Usage unavailable"),
                "{width}: {texts:?}"
            );
            // The reason is the state's tooltip, and what a screen reader
            // hears with it.
            let state = &app.account_ui;
            let layout = layout_of(width, &shown_columns(state, &[Provider::Antigravity]));
            let spoken = accessible(
                row(&app, state.account(&id).unwrap(), &layout, None, None, None),
                iced::Size::new(width, 400.0),
            );
            assert!(
                spoken
                    .iter()
                    .any(|(label, _, _)| *label == format!("Usage unavailable. {reason}")),
                "{width}: {spoken:?}"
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
            count(
                "Codex CLI not found on PATH. Install it; Accounts will pick it up automatically."
            ),
            1
        );
        assert_eq!(count("Install Codex"), 1);
        assert!(
            !texts.iter().any(|text| text.starts_with("Check failed:")),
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
        Some(menu(app, app.account_ui.account(id)?, None, None))
    }

    /// The account whose menu is open, asking or not.
    pub(in crate::app) fn menu_account(app: &Cagents) -> Option<AccountId> {
        app.account_ui.table.menu.clone()
    }

    /// The account menu that is open, asking or not.
    pub(in crate::app) fn open_menu(app: &Cagents) -> Option<Element<'_, Message>> {
        let id = app.account_ui.table.menu.as_ref()?;
        Some(menu(app, app.account_ui.account(id)?, None, None))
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
            let element = actions(app, state, None, None);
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
                let element = menu(&app, account, None, None);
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
    fn a_reported_plan_stays_in_the_subtitle_without_moving_usage_or_actions() {
        let session_of = |reported: &str, width: f32| {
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
            let size = iced::Size::new(width, 600.0);
            let nodes = accessible(table(&app, width), size);
            let bounds = |label: &str| {
                nodes
                    .iter()
                    .find(|(name, _, _)| name == label)
                    .map(|(_, bounds, _)| *bounds)
            };
            // The provider warns of this session, which says it is low.
            let session =
                bounds("Session: 18% left. Running low").expect("session usage remains readable");
            // The menu is the row's one control: usage keeps itself current.
            assert!(bounds("Check now").is_none(), "{reported} {width}");
            {
                let label = "Account actions";
                let target = bounds(label).expect("essential action remains accessible");
                assert_eq!(target.width, design::COMPACT_CONTROL_SIZE);
                assert_eq!(target.height, design::COMPACT_CONTROL_SIZE);
                if target.y < session.y + session.height && session.y < target.y + target.height {
                    assert!(target.x >= session.x + session.width, "{reported} {width}");
                }
                assert!(
                    target.x + target.width <= width && target.y + target.height <= size.height
                );
                let messages = press(table(&app, width), size, label);
                assert!(
                    matches!(messages.as_slice(), [Message::AccountUi(Action::Menu(Some(account)))] if account == &id)
                );
            }
            session
        };
        for width in [360.0, 520.0, 800.0, 920.0, 1_200.0] {
            let baseline = session_of("Ultra", width);
            for reported in [
                "Max 5x",
                "Max 20x",
                "Fixture Horizon",
                "mAX / EDU · Preview!",
                "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX",
            ] {
                assert_eq!(
                    session_of(reported, width),
                    baseline,
                    "reported plan {reported:?} must not shift usage at {width}"
                );
            }
        }
    }

    /// What `element`, laid out in `size`, names for a screen reader: each
    /// node's label, bounds and whether it can be used.
    fn accessible(
        element: Element<'_, Message>,
        size: iced::Size,
    ) -> Vec<(String, iced::Rectangle, bool)> {
        use iced::advanced::mouse;
        use iced::runtime::{UserInterface, user_interface::Cache};

        let mut renderer = crate::app::tests::headless_renderer();
        let mut ui = UserInterface::build(element, size, Cache::new(), &mut renderer);
        ui.draw(
            &mut renderer,
            &cosmic::theme::active(),
            &iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
        tree.root()
            .iter()
            .chain(tree.children())
            .filter_map(|node| {
                let node = node.node();
                let label = node.label()?.to_owned();
                let bounds = node.bounds()?;
                Some((
                    label,
                    iced::Rectangle {
                        x: bounds.x0 as f32,
                        y: bounds.y0 as f32,
                        width: (bounds.x1 - bounds.x0) as f32,
                        height: (bounds.y1 - bounds.y0) as f32,
                    },
                    !node.is_disabled(),
                ))
            })
            .fold(Vec::new(), |mut nodes, node| {
                // The tree's root lists some nodes among its children too.
                if !nodes.contains(&node) {
                    nodes.push(node);
                }
                nodes
            })
    }

    /// The radio buttons `element`, laid out in `size`, offers a screen
    /// reader: each one's name, whether it is checked, and what more it says.
    fn radios(
        element: Element<'_, Message>,
        size: iced::Size,
    ) -> Vec<(String, bool, Option<String>)> {
        use iced::advanced::mouse;
        use iced::runtime::{UserInterface, user_interface::Cache};
        use iced_accessibility::accesskit::{Role, Toggled};

        let mut renderer = crate::app::tests::headless_renderer();
        let mut ui = UserInterface::build(element, size, Cache::new(), &mut renderer);
        ui.draw(
            &mut renderer,
            &cosmic::theme::active(),
            &iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let mut found: Vec<(String, bool, Option<String>)> = Vec::new();
        for node in tree.root().iter().chain(tree.children()) {
            let node = node.node();
            if node.role() != Role::RadioButton {
                continue;
            }
            let radio = (
                node.label().unwrap_or_default().to_owned(),
                node.toggled() == Some(Toggled::True),
                node.description().map(str::to_owned),
            );
            if !found.contains(&radio) {
                found.push(radio);
            }
        }
        found
    }

    /// The messages a click on the control `element` names `label` sends.
    fn press(element: Element<'_, Message>, size: iced::Size, label: &str) -> Vec<Message> {
        use iced::advanced::{clipboard, mouse};
        use iced::runtime::{UserInterface, user_interface::Cache};

        let mut renderer = crate::app::tests::headless_renderer();
        let mut ui = UserInterface::build(element, size, Cache::new(), &mut renderer);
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
            .find(|node| node.node().label() == Some(label))
            .and_then(|node| node.node().bounds())
            .unwrap_or_else(|| panic!("a control named {label:?}"));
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
        messages
    }

    /// A row with no figures worth reading says why in their place, with
    /// the way to put it right, and what failed beneath it.
    #[test]
    fn a_row_without_figures_says_why_and_offers_the_remedy() {
        let now = 10 * schedule::MANUAL_DEBOUNCE;
        let state = State {
            now_ms: now,
            ..State::default()
        };
        let mut account = account_with(Provider::Codex, 1, None);
        let id = account.id.clone();
        let problem_of = |account: &AccountState| problem(&state, account, now);

        let checking = problem_of(&account).expect("a first check is pending");
        assert_eq!(checking.text, "Checking…");
        assert!(checking.busy && checking.remedy.is_none());

        account.usage_for_test().failure = Some("Codex could not read usage just now.".into());
        let failed = problem_of(&account).unwrap();
        assert_eq!(failed.text, "Couldn't check usage");
        assert!(matches!(
            failed.remedy,
            Some(("Try again", Some(Message::AccountUi(Action::Refresh(ref retried))))) if *retried == id
        ));
        // The figures' place says the check failed; beneath is why.
        assert_eq!(
            failure_caption(&account, now).unwrap(),
            "Codex could not read usage just now"
        );
        account.schedule_for_test().start(Trigger::Manual, now);
        let retrying = problem_of(&account).unwrap();
        assert_eq!(retrying.text, "Checking…");
        assert!(retrying.busy);
        assert_eq!(
            failure_caption(&account, now).unwrap(),
            "Check failed: Codex could not read usage just now · checking again…"
        );
        account.schedule_for_test().fail(now + 1);

        // Signed out says so ahead of a failed check, and signs in again.
        account.usage_for_test().snapshot = Some(UsageSnapshot::state(
            UsageStatus::NeedsLogin,
            "Signed out",
            now,
        ));
        let signed_out = problem_of(&account).unwrap();
        assert_eq!(signed_out.text, "Signed out");
        assert!(matches!(
            signed_out.remedy,
            Some(("Sign in again", Some(Message::AccountUi(Action::SignIn(ref signed))))) if *signed == id
        ));

        // Figures are figures, even beside a failed check: the caption
        // beneath says how old the kept figures are.
        let resets_at = unix_seconds(now) + 3_600;
        let mut account = account_with(Provider::Codex, 1, Some((0.4, resets_at)));
        assert!(problem_of(&account).is_none());
        account.usage_for_test().failure = Some("Codex did not answer".into());
        assert!(problem_of(&account).is_none());
        let observed = account
            .usage_for_test()
            .snapshot
            .as_ref()
            .unwrap()
            .observed_at;
        assert_eq!(
            failure_caption(&account, observed).unwrap(),
            "Check failed: Codex did not answer · showing figures from just now"
        );
        assert_eq!(
            failure_caption(&account, observed + 2 * 60 * 60 * 1_000).unwrap(),
            "Check failed: Codex did not answer · showing figures from 2 hours ago"
        );
        let older = failure_caption(&account, observed + 10 * 24 * 60 * 60 * 1_000).unwrap();
        assert!(
            older.starts_with("Check failed: Codex did not answer · showing figures from ")
                && !older.contains("from on "),
            "{older}"
        );
        account
            .usage_for_test()
            .snapshot
            .as_mut()
            .unwrap()
            .observed_at = 0;
        assert_eq!(
            failure_caption(&account, now).unwrap(),
            "Check failed: Codex did not answer · showing the last figures"
        );

        // Used up says when it is back.
        let mut account = account_with(Provider::Codex, 1, Some((1.0, resets_at)));
        account.usage_for_test().snapshot.as_mut().unwrap().status = UsageStatus::Limited;
        let used_up = problem_of(&account).unwrap();
        assert!(
            used_up.text.starts_with("Used up · back "),
            "{}",
            used_up.text
        );
    }

    #[test]
    fn a_meter_says_when_its_forecast_runs_it_out_before_the_reset() {
        use cagents_ui_accounts::forecast::Pace;
        let now = 1_790_000_000_000;
        let now_seconds = unix_seconds(now);
        let window = UsageWindow {
            key: "weekly".into(),
            kind: account::WindowKind::Weekly,
            label: "Weekly".into(),
            used: 0.4,
            resets_at: Some(now_seconds + 3 * 86_400),
            span_secs: Some(7 * 86_400),
            binding: false,
        };
        let at = now_seconds as u64 + 5 * 3_600;
        let forecast = |verdict| WindowForecast {
            kind: account::WindowKind::Weekly,
            left: 0.6,
            observed_at: now_seconds as u64,
            resets_at: Some(now_seconds as u64 + 3 * 86_400),
            period: 7 * 86_400,
            pace: Pace::Rough(1e-5),
            verdict,
        };
        let runs_out = forecast(Verdict::RunsOut {
            at,
            earliest: at - 3_600,
            latest: None,
            resets_at: Some(now_seconds as u64 + 3 * 86_400),
        });
        let lasts = forecast(Verdict::LastsUntilReset {
            resets_at: Some(now_seconds as u64 + 3 * 86_400),
        });
        let texts = |forecast: &WindowForecast, narrow: bool| {
            rendered_texts(
                meter(
                    Some(&window),
                    Some(forecast),
                    None,
                    now,
                    AccountUsageDisplay::Left,
                    None,
                    false,
                    narrow,
                ),
                METER_WIDTH,
            )
        };
        let countdown = reset_countdown(&window, now).unwrap();
        let out = format!(
            "out {}",
            cagents_ui_accounts::forecast::approximate_moment(at, now_seconds as u64)
        );
        let wide = texts(&runs_out, false);
        assert!(wide.contains(&"60%".to_owned()), "{wide:?}");
        assert!(wide.contains(&format!("{out} · {countdown}")), "{wide:?}");
        // A narrow meter keeps only when it runs out.
        let narrow = texts(&runs_out, true);
        assert!(narrow.contains(&out), "{narrow:?}");
        // One that only the fastest plausible pace runs out says it may.
        let may = forecast(Verdict::MayRunOut {
            earliest: at,
            resets_at: Some(now_seconds as u64 + 3 * 86_400),
        });
        let maybe = texts(&may, false);
        assert!(
            maybe.contains(&format!("may run out · {countdown}")),
            "{maybe:?}"
        );
        // One that lasts says only when it resets.
        let lasting = texts(&lasts, false);
        assert!(lasting.contains(&countdown), "{lasting:?}");
        assert!(
            !lasting.iter().any(|text| text.starts_with("out ")),
            "{lasting:?}"
        );
    }

    /// The reader chose an account that is running out while another has
    /// more to spare: its row says so, with the switch beside it.
    #[test]
    fn a_chosen_account_running_out_suggests_the_one_with_more_to_spare() {
        use cagents_ui_accounts::forecast::Pace;
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let now = 1_790_000_000_000;
        app.account_ui.now_ms = now;
        let pinned = app.account_ui.add_managed_fixture(Provider::Claude, 301);
        let other = app.account_ui.add_managed_fixture(Provider::Claude, 302);
        let mut registry = app.account_ui.registry.clone();
        registry.set_default(&app.account_ui.account(&pinned).unwrap().account);
        app.account_ui.set_registry(registry);
        let next_up = |forecasts: &mut forecast::Forecasts| {
            forecasts.next_up.insert(
                Provider::Claude,
                forecast::NextUp {
                    account: other.clone(),
                    remaining_basis_points: 6_000,
                    window_remaining_basis_points: 4_300,
                    window: crate::account::routing::ScoredWindow::Session,
                },
            );
        };
        let mut forecasts = forecast::Forecasts::default();
        next_up(&mut forecasts);
        app.account_ui.forecasts = Arc::new(forecasts);
        // An account that lasts needs no advice.
        assert!(suggestion(&app, Provider::Claude).is_none());

        let now_seconds = unix_seconds(now) as u64;
        let mut forecasts = forecast::Forecasts::default();
        next_up(&mut forecasts);
        forecasts.accounts.insert(
            pinned.clone(),
            forecast::AccountForecast {
                weekly: Some(WindowForecast {
                    kind: account::WindowKind::Weekly,
                    left: 0.1,
                    observed_at: now_seconds,
                    resets_at: Some(now_seconds + 3 * 86_400),
                    period: 7 * 86_400,
                    pace: Pace::Rough(1e-5),
                    verdict: Verdict::RunsOut {
                        at: now_seconds + 7_200,
                        earliest: now_seconds + 3_600,
                        latest: None,
                        resets_at: Some(now_seconds + 3 * 86_400),
                    },
                }),
                session: None,
                chart: None,
            },
        );
        app.account_ui.forecasts = Arc::new(forecasts);
        assert_eq!(
            suggestion(&app, Provider::Claude).map(|(id, next)| (id.clone(), next.account.clone())),
            Some((pinned.clone(), other.clone()))
        );
        let name = app
            .account_ui
            .display_name(app.account_ui.account(&other).unwrap());
        let (_, layout) = table_layout(&app.account_ui, 1_200.0);
        let size = iced::Size::new(1_200.0 - 2.0 * GUTTER, 900.0);
        let shown = rendered_texts(group(&app, Provider::Claude, &layout, None), size.width);
        assert!(
            shown.contains(&format!("{name} has more to spare")),
            "{shown:?}"
        );
        let switch = press(
            group(&app, Provider::Claude, &layout, None),
            size,
            &format!("Start new chats on {name}"),
        );
        assert!(
            matches!(switch.as_slice(), [Message::AccountUi(Action::SetDefault(id))] if *id == other),
            "{switch:?}"
        );

        // While cagents chooses, it moves on by itself.
        let mut registry = app.account_ui.registry.clone();
        registry.set_automatic(Provider::Claude);
        app.account_ui.set_registry(registry);
        assert!(suggestion(&app, Provider::Claude).is_none());
    }

    /// Each provider's accounts are a choice of where new chats start:
    /// Automatic, or one account. While cagents chooses, the account it
    /// starts on is marked as in use rather than as the reader's choice.
    #[test]
    fn the_account_new_chats_start_on_is_a_choice_that_says_who_made_it() {
        use crate::ui_controls::Choice;

        let mut app = crate::app::tests::context_inspector_test_app(false);
        let first = app.account_ui.add_managed_fixture(Provider::Claude, 401);
        app.account_ui.add_managed_fixture(Provider::Claude, 402);
        let system = Account::system(Provider::Claude).id();
        // Listed, as a system login is once its CLI reports usage.
        app.account_ui
            .account_mut(&system)
            .unwrap()
            .usage_for_test()
            .present = true;
        let name = |app: &Cagents, id: &AccountId| {
            app.account_ui
                .display_name(app.account_ui.account(id).unwrap())
        };
        let size = iced::Size::new(1_200.0 - 2.0 * GUTTER, 900.0);
        let labels = |app: &Cagents| {
            let (_, layout) = table_layout(&app.account_ui, 1_200.0);
            accessible(group(app, Provider::Claude, &layout, None), size)
                .into_iter()
                .map(|(label, _, _)| label)
                .collect::<Vec<_>>()
        };
        let texts = |app: &Cagents| {
            let (_, layout) = table_layout(&app.account_ui, 1_200.0);
            rendered_texts(group(app, Provider::Claude, &layout, None), size.width)
        };

        // While cagents chooses, it starts on the system login.
        let starts = app.starts_new_work(Provider::Claude).unwrap();
        assert!(starts.automatic);
        assert_eq!(app.default_account(Provider::Claude).id(), system);
        let state = &app.account_ui;
        assert_eq!(
            choice_of(&starts, state.account(&system).unwrap()),
            Choice::InUse
        );
        assert_eq!(
            choice_of(&starts, state.account(&first).unwrap()),
            Choice::Off
        );
        let shown = labels(&app);
        for label in [
            format!(
                "Choose the {} account automatically",
                Provider::Claude.label()
            ),
            format!("Start new chats on {}", name(&app, &system)),
            format!("Start new chats on {}", name(&app, &first)),
        ] {
            assert!(shown.contains(&label), "{label}: {shown:?}");
        }
        // A screen reader hears radio buttons, with Automatic checked and
        // the account it chose saying so.
        let automatic_name = format!(
            "Choose the {} account automatically",
            Provider::Claude.label()
        );
        let (_, layout) = table_layout(&app.account_ui, 1_200.0);
        let heard = radios(group(&app, Provider::Claude, &layout, None), size);
        let heard_as = |heard: &[(String, bool, Option<String>)], label: &str| {
            heard
                .iter()
                .find(|(name, _, _)| name == label)
                .map(|(_, checked, description)| (*checked, description.clone()))
                .unwrap_or_else(|| panic!("a radio named {label:?}: {heard:?}"))
        };
        assert_eq!(heard_as(&heard, &automatic_name), (true, None));
        let (checked, description) = heard_as(
            &heard,
            &format!("Start new chats on {}", name(&app, &system)),
        );
        assert!(!checked);
        assert!(
            description.is_some_and(|description| description.contains("chosen automatically")),
            "{heard:?}"
        );
        assert_eq!(
            heard_as(
                &heard,
                &format!("Start new chats on {}", name(&app, &first))
            ),
            (false, None)
        );
        let shown = texts(&app);
        assert!(shown.contains(&"Automatic".to_owned()), "{shown:?}");
        // The choice is the radio, not a badge beside a name.
        for badge in ["Default", "Used for new chats", "Most to spare"] {
            assert!(!shown.contains(&badge.to_owned()), "{badge}: {shown:?}");
        }
        let (_, layout) = table_layout(&app.account_ui, 1_200.0);
        let chosen = press(
            group(&app, Provider::Claude, &layout, None),
            size,
            &format!("Start new chats on {}", name(&app, &first)),
        );
        assert!(
            matches!(chosen.as_slice(), [Message::AccountUi(Action::SetDefault(id))] if *id == first),
            "{chosen:?}"
        );

        // The status bar's switcher checks the account new work starts on.
        // While cagents chooses there is no default, and its checked row
        // says so to a screen reader, as its tag does to the eye.
        fn switcher<'a>(app: &'a Cagents, shown: &AccountId) -> Element<'a, Message> {
            app.account_switcher(Provider::Claude, shown, app.account_ui.now_ms)
        }
        let checked = rendered_texts(switcher(&app, &system), 360.0);
        assert!(
            !checked.contains(&"Used for new chats".to_owned()),
            "{checked:?}"
        );
        assert!(checked.contains(&"Automatic".to_owned()), "{checked:?}");
        let spoken = accessible(switcher(&app, &system), iced::Size::new(360.0, 600.0))
            .into_iter()
            .map(|(label, _, _)| label)
            .collect::<Vec<_>>();
        let system_name = name(&app, &system);
        assert!(
            spoken.contains(&format!("{system_name}, chosen automatically")),
            "{spoken:?}"
        );
        assert!(
            !spoken.contains(&format!("Use {system_name} by default")),
            "{spoken:?}"
        );
        let inspected = rendered_texts(switcher(&app, &first), 360.0);
        assert!(
            inspected.contains(&"Used for new chats".to_owned()),
            "{inspected:?}"
        );
        // A managed account is what the switcher lists, and the CLI's own
        // login is named for what it is, so neither row says where it lives
        // on a line of its own.
        assert!(
            !inspected.contains(&"Managed account".to_owned()),
            "{inspected:?}"
        );
        assert_eq!(
            inspected
                .iter()
                .filter(|text| **text == system_name)
                .count(),
            1,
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

        // A default the reader chose is their choice, and Automatic is not.
        let mut registry = app.account_ui.registry.clone();
        registry.set_default(&app.account_ui.account(&first).unwrap().account);
        app.account_ui.set_registry(registry);
        let starts = app.starts_new_work(Provider::Claude).unwrap();
        assert!(!starts.automatic);
        let state = &app.account_ui;
        assert_eq!(
            choice_of(&starts, state.account(&first).unwrap()),
            Choice::Chosen
        );
        assert_eq!(
            choice_of(&starts, state.account(&system).unwrap()),
            Choice::Off
        );
        let (_, layout) = table_layout(&app.account_ui, 1_200.0);
        let heard = radios(group(&app, Provider::Claude, &layout, None), size);
        assert_eq!(heard_as(&heard, &automatic_name), (false, None));
        assert_eq!(
            heard_as(
                &heard,
                &format!("Start new chats on {}", name(&app, &first))
            ),
            (true, None)
        );
        assert_eq!(
            heard_as(
                &heard,
                &format!("Start new chats on {}", name(&app, &system))
            ),
            (false, None)
        );
        let first_name = name(&app, &first);
        let spoken = accessible(switcher(&app, &first), iced::Size::new(360.0, 600.0))
            .into_iter()
            .map(|(label, _, _)| label)
            .collect::<Vec<_>>();
        assert!(
            spoken.contains(&format!("Use {first_name} by default")),
            "{spoken:?}"
        );
        let checked = rendered_texts(switcher(&app, &first), 360.0);
        assert!(
            !checked
                .iter()
                .any(|text| text == "Default" || text == "Automatic"),
            "{checked:?}"
        );
        let (_, layout) = table_layout(&app.account_ui, 1_200.0);
        let automatic = press(
            group(&app, Provider::Claude, &layout, None),
            size,
            &format!(
                "Choose the {} account automatically",
                Provider::Claude.label()
            ),
        );
        assert!(
            matches!(
                automatic.as_slice(),
                [Message::AccountUi(Action::SetAutomatic(Provider::Claude))]
            ),
            "{automatic:?}"
        );
    }

    /// A heading folds its accounts away, and shows their history above
    /// them on request.
    #[test]
    fn a_heading_folds_its_accounts_and_shows_their_history() {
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
        let unavailable = "Usage history isn't available from this device.".to_owned();
        let texts = |app: &Cagents, width: f32| {
            let (_, layout) = table_layout(&app.account_ui, width);
            rendered_texts(
                group(app, Provider::Claude, &layout, None),
                width - 2.0 * GUTTER,
            )
        };
        let account_name = |app: &Cagents| {
            let state = &app.account_ui;
            state.name(state.account(&id).unwrap(), false)
        };
        // History is shown on request, not by default.
        let shown = texts(&app, 1_400.0);
        assert!(!shown.contains(&unavailable), "{shown:?}");
        assert!(shown.contains(&account_name(&app)), "{shown:?}");
        // The heading's controls, its history toggle among them, all fit in
        // the heading, apart.
        let size = iced::Size::new(1_400.0 - 2.0 * GUTTER, 2_000.0);
        let (_, layout) = table_layout(&app.account_ui, 1_400.0);
        let controls = accessible(group(&app, Provider::Claude, &layout, None), size);
        let bounds = |label: String| {
            controls
                .iter()
                .find(|(name, _, _)| *name == label)
                .map(|(_, bounds, _)| *bounds)
                .unwrap_or_else(|| panic!("a control named {label:?}: {controls:?}"))
        };
        let history = bounds(format!("{} usage history", Provider::Claude.label()));
        let menu = bounds(format!("{} actions", Provider::Claude.label()));
        let account_actions = bounds("Account actions".to_owned());
        for control in [history, menu] {
            assert!(control.x + control.width <= size.width + 0.5, "{control:?}");
        }
        assert!(history.x + history.width <= menu.x, "{history:?} {menu:?}");
        // The heading's menu lines up with each row's.
        assert!(
            (menu.x + menu.width - (account_actions.x + account_actions.width)).abs() < 1.0,
            "{menu:?} {account_actions:?}"
        );
        drop(app.update(Message::AccountUi(Action::History(Provider::Claude))));
        for width in [1_400.0, 560.0] {
            let shown = texts(&app, width);
            assert!(shown.contains(&unavailable), "width {width}: {shown:?}");
            assert!(
                !shown.iter().any(|text| text.contains("History starts now")
                    || text.contains("Not enough history")
                    || text.contains("too soon to tell")
                    || text.contains("Weekly forecast")),
                "width {width}: {shown:?}"
            );
        }
        // Folded, the heading stays and its accounts go.
        drop(app.update(Message::AccountUi(Action::Collapse(Provider::Claude))));
        let folded = texts(&app, 1_400.0);
        assert!(
            folded.contains(&Provider::Claude.label().to_owned()),
            "{folded:?}"
        );
        assert!(!folded.contains(&account_name(&app)), "{folded:?}");
        assert!(!folded.contains(&unavailable), "{folded:?}");
        drop(app.update(Message::AccountUi(Action::Collapse(Provider::Claude))));
        assert!(texts(&app, 1_400.0).contains(&account_name(&app)));
    }
}
