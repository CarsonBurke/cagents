use super::*;

/// The first of a provider's choices of account: leaving it to cagents, which
/// then has what they have `left` this week together.
pub(super) fn automatic_row<'a>(
    provider: Provider,
    chosen: bool,
    layout: &Layout,
    left: Option<UsageFigure>,
) -> Element<'a, Message> {
    let radio = crate::interaction::tooltip(
        crate::ui_controls::choice_radio(
            if chosen {
                crate::ui_controls::Choice::Chosen
            } else {
                crate::ui_controls::Choice::Off
            },
            format!("Auto for {}", provider.label()),
            Some(Message::AccountUi(Action::SetAutomatic(provider))),
        ),
        "cagents picks the account for each new chat by what every account has left",
    );
    let cells = left.map_or_else(Vec::new, |left| {
        let mut figure = Some(crate::interaction::tooltip(
            crate::ui_controls::labelled(
                design::body(percentage(&left).to_owned())
                    .wrapping(cosmic::iced::widget::text::Wrapping::None),
                format!("Week: {} across all accounts", left.text),
            ),
            format!("{} this week across all accounts", left.text),
        ));
        layout
            .columns
            .iter()
            .map(|column| {
                let figure = (*column == Column::Weekly).then(|| figure.take()).flatten();
                (
                    column.width(layout.meter),
                    figure.unwrap_or_else(|| iced::widget::Space::new().into()),
                )
            })
            .collect()
    });
    line(
        radio,
        design::body("Auto").into(),
        cells,
        iced::widget::Space::new().into(),
        ACTIONS_WIDTH,
        AUTOMATIC_ROW_HEIGHT,
    )
}

/// Where the reader set `provider`'s new chats to start on an account that
/// is running out while another has more to spare: that account, and the
/// one with more. Once it is out they start on another by themselves.
pub(super) fn suggestion(
    app: &Cagents,
    provider: Provider,
) -> Option<(&AccountId, &forecast::NextUp)> {
    let state = &app.account_ui;
    if state.registry.automatic(provider) {
        return None;
    }
    let pinned = state
        .of(provider)
        .find(|account| state.registry.is_default(&account.account))?;
    if state.new_work_account(provider, state.now_ms).id() != pinned.id {
        return None;
    }
    let next = state.forecasts.next_up.get(&provider)?;
    let alternative = state.account(&next.account)?;
    if next.account == pinned.id
        || !listed(state, alternative)
        || state.login_conflict(alternative).is_some()
    {
        return None;
    }
    let forecast = state.forecasts.accounts.get(&pinned.id);
    let has_week = pinned
        .headline(state.now_ms)
        .is_some_and(|window| window.kind == account::WindowKind::Weekly);
    let lead_forecast = if has_week {
        forecast.and_then(|forecast| forecast.weekly.as_ref())
    } else {
        forecast.and_then(|forecast| forecast.weekly.as_ref().or(forecast.session.as_ref()))
    };
    let running_out = lead_forecast.is_some_and(|window| {
        matches!(
            window.verdict,
            Verdict::RunsOut { .. } | Verdict::Exhausted { .. }
        )
    });
    let limited = pinned
        .usage()
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.summary(state.now_ms).needs_attention);
    (running_out || limited).then_some((&pinned.id, next))
}

/// A list line: the leading choice, the account filling what the fixed
/// columns leave, the fixed columns, and the actions `actions_width` wide.
pub(super) fn line<'a>(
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

pub(super) const ROW_HEIGHT: f32 = 56.0;
pub(super) const AUTOMATIC_ROW_HEIGHT: f32 = 44.0;
pub(super) const POOL_ROW_HEIGHT: f32 = 44.0;
/// Where an account's name begins in its row: past the line's padding and
/// the choice before the name.
pub(super) const NAME_INSET: f32 = ROW_INSET + LEADING_WIDTH + COLUMN_SPACING;
/// From the card's edge to an account's choice.
pub(super) const ROW_INSET: f32 = space::S;

/// A plan as the row states it under its provider's heading, which already
/// says whose plan it is: Antigravity's "Google AI Pro" is "Pro".
pub(super) fn short_plan(provider: Provider, plan: &str) -> &str {
    match provider {
        Provider::Antigravity => plan
            .strip_prefix("Google AI ")
            .filter(|tier| !tier.trim().is_empty())
            .unwrap_or(plan),
        _ => plan,
    }
}

/// What stands for a figure there is none of: a dash, which says why when
/// pointed at or read aloud.
pub(super) fn dash<'a>(reason: String) -> Element<'a, Message> {
    crate::interaction::tooltip(
        crate::ui_controls::labelled(design::caption("—"), reason.clone()),
        reason,
    )
}

/// Why `account` has no figure for `limit`, such as "weekly limit".
fn not_reported(account: &AccountState, limit: &str) -> String {
    format!(
        "{} reported no {limit} for this account",
        account.account.provider.label()
    )
}

/// What stands in an account's figures' place while it has none worth
/// reading, with the way to put it right.
pub(super) struct Problem {
    pub(super) icon: Icon,
    pub(super) text: String,
    /// What the words alone leave out, such as the error a check returned.
    pub(super) tip: Option<String>,
    /// The remedy, as a button beside the words.
    pub(super) remedy: Option<(&'static str, Option<Message>)>,
    /// The state is something cagents is doing, so a spinner leads it.
    pub(super) busy: bool,
}

impl Problem {
    /// Whether its remedy is to check the account again.
    fn offers_retry(&self) -> bool {
        matches!(self.remedy, Some(("Try again", _)))
    }
}

/// What stands in `account`'s figures' place, if anything.
pub(super) fn problem(state: &State, account: &AccountState, now: Millis) -> Option<Problem> {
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
            // A variable cagents was started with may look like the way to go
            // on without signing in.
            tip: snapshot
                .and_then(|snapshot| snapshot.detail.clone())
                .into_iter()
                .chain(withheld_key_tip(state, account))
                .reduce(|said, more| format!("{said}\n{more}")),
            remedy: (!account.account.is_brokered()).then(|| {
                (
                    "Sign in again",
                    Some(Message::AccountUi(Action::SignIn(id.clone()))),
                )
            }),
            busy: false,
        });
    }
    if let Some(snapshot) = snapshot.filter(|snapshot| snapshot.plan_unused()) {
        return Some(Problem {
            icon: Icon::Unavailable,
            text: snapshot.off_plan_label().to_owned(),
            tip: match snapshot.key_setting.as_deref() {
                Some(setting) => Some(key_setting_tip(state, account, setting)),
                None => snapshot.detail.clone(),
            },
            remedy: None,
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
                text: if usage.identity.is_some() {
                    "No usage reported".to_owned()
                } else {
                    "Unavailable".to_owned()
                },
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
    // Keep showing the week and session meters when only the shorter limit
    // ran out while the main week still has headroom; replace the row with an
    // out-of-usage notice only when the leading week itself is spent or the
    // provider refused work beyond what the meters explain.
    let summary = snapshot.summary(now);
    if summary.standing == UsageStatus::Limited
        && (summary.limited_beyond || summary.lead.is_none_or(|window| window.used >= 1.0))
    {
        return Some(Problem {
            icon: Icon::UsageLimit,
            text: if account::reports_usage_limits(account.account.provider) {
                out_of_usage(snapshot, None, false, now)
            } else {
                "No usage available".to_owned()
            },
            tip: snapshot.detail.clone(),
            remedy: None,
            busy: false,
        });
    }
    None
}

/// Which setting `account`'s work goes to, or goes elsewhere by, and where it
/// is set. Only an account that is also signed in to a plan has anything to go
/// back to: a key may be the only sign-in, chosen as such.
pub(super) fn key_setting_tip(state: &State, account: &AccountState, setting: &str) -> String {
    if account::codex_settings::sends_elsewhere(setting) {
        // The file may be a link to the reader's own, which other accounts
        // and Codex itself go by too.
        let file = settings_file(state, account, account::codex_settings::FILE);
        return format!(
            "This account's config.toml sets {setting}, so Codex sends its work there. {UNTOLD_PAYER} To use only the account's own sign-in, remove it from {file}. Other accounts may share that file."
        );
    }
    let shell = account
        .usage()
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.shell_key.as_ref());
    let file = settings_file(state, account, account::claude_settings::FILE);
    let own_key = shell.is_some_and(|shell| shell.own_key);
    if let Some(route) = shell.and_then(|shell| shell.route.as_deref()) {
        if own_key {
            return format!(
                "{route} is set where cagents was started, so Claude sends this account's work to that address with {setting} from {file}. Whoever runs the address bills for it."
            );
        }
        return route_tip(route, setting);
    }
    let in_shell = shell.is_some() && !own_key;
    if !in_shell && account::redirects(setting) {
        return format!(
            "This account's settings.json sets {setting}, which changes where Claude sends its requests, or the sign-in it sends with them. {UNTOLD_PAYER} To use only the account's own sign-in, remove it from {file}."
        );
    }
    if in_shell && account.plan().is_some() {
        format!(
            "{setting} is set where cagents was started and you approved it in Claude, so Claude uses that instead of the plan you signed in to. To use the plan, start cagents without it."
        )
    } else if in_shell {
        format!("Claude uses {setting} from where cagents was started.")
    } else if account.plan().is_some() {
        format!(
            "This account's settings.json sets {setting}, so Claude uses that instead of the plan you signed in to. To use the plan, remove it from {file}."
        )
    } else {
        format!("Claude uses {setting} from {file}.")
    }
}

/// Where the variable `route` has an account's requests go, and who pays for
/// them there. `setting` is what they are sent with, or `route` itself.
fn route_tip(route: &str, setting: &str) -> String {
    if !account::redirects(route) {
        format!(
            "{route} is set where cagents was started, so Claude sends this account's work to that cloud provider, which bills it. To use the account's own sign-in, start cagents without it."
        )
    } else if setting == route {
        format!(
            "{route} is set where cagents was started, so Claude sends this account's work to that address. {UNTOLD_PAYER} Limits shown here are those of the account's own sign-in, which may not be what pays."
        )
    } else {
        format!(
            "{route} and {setting} are set where cagents was started, so Claude sends this account's work to that address with that credential. Whoever runs the address bills for it."
        )
    }
}

/// The gateway or cloud provider cagents was started with that the chats of
/// `account`, which the person added, go without, and how to have them use it.
pub(super) fn left_route_tip(state: &State, account: &AccountState) -> Option<String> {
    let route = left_route(account)?;
    let file = settings_file(state, account, account::claude_settings::FILE);
    Some(format!(
        "{route} is set where cagents was started, but this account's work goes without it. To have it use {route}, add it to {file} with the key or token that goes with it."
    ))
}

fn left_route(account: &AccountState) -> Option<&str> {
    let shell = account.usage().snapshot.as_ref()?.shell_key.as_ref()?;
    shell.route.as_deref().filter(|_| shell.added)
}

/// What of the environment cagents was started with `account`'s chats go
/// without, or which sign-in they take from it, and more on it.
pub(super) fn from_shell(state: &State, account: &AccountState) -> Option<(String, String)> {
    if let Some(tip) = left_route_tip(state, account) {
        let route = left_route(account)?;
        return Some((format!("{route} from your shell isn't used here"), tip));
    }
    let shell = account.usage().snapshot.as_ref()?.shell_key.as_ref()?;
    let withheld = withheld_key_tip(state, account);
    if let Some(name) = &shell.sign_in {
        let used = format!(
            "{name} is set where cagents was started, so Claude uses that sign-in instead of one stored for this account. To use the stored one, start cagents without it."
        );
        let tip = [Some(used), withheld].into_iter().flatten();
        return Some((
            format!("{name} from your shell is used here"),
            tip.collect::<Vec<_>>().join("\n"),
        ));
    }
    let tip = withheld?;
    let caption = match shell.withheld.as_slice() {
        [only] => format!("{only} from your shell isn't used here"),
        _ => "Keys from your shell aren't used here".to_owned(),
    };
    Some((caption, tip))
}

/// The file `name` in `account`'s home, as the reader would look for it.
fn settings_file(state: &State, account: &AccountState, name: &str) -> String {
    match account.account.resolved_home() {
        Some(home) => state
            .display_home_path(&home.join(name).to_string_lossy())
            .into_owned(),
        None => format!("its {name}"),
    }
}

/// Which credentials cagents was started with that `account`'s chats go
/// without, and how to have them use one after all.
pub(super) fn withheld_key_tip(state: &State, account: &AccountState) -> Option<String> {
    let shell = account.usage().snapshot.as_ref()?.shell_key.as_ref()?;
    let (names, them) = match shell.withheld.as_slice() {
        [] => return None,
        [only] => (format!("{only} is"), "it"),
        [first @ .., last] => (format!("{} and {last} are", first.join(", ")), "them"),
    };
    let file = settings_file(state, account, account::claude_settings::FILE);
    if shell.own_key {
        // Claude's record of approved keys changes nothing there.
        return Some(format!(
            "{names} set where cagents was started, but new chats go without {them} and use the sign-in that {file} sets."
        ));
    }
    let approve = if shell.approval_unread {
        " cagents couldn't read whether you approved the key in Claude."
    } else {
        ""
    };
    // Approving the key brings back none of the others.
    let or_approve = if !shell.approval_unread && shell.withheld == ["ANTHROPIC_API_KEY"] {
        ", or run claude in a terminal and approve the key there"
    } else {
        ""
    };
    Some(format!(
        "{names} set where cagents was started, but new chats go without {them} and use this account's own sign-in.{approve} To use {them}, add {them} to {file}{or_approve}."
    ))
}

/// What follows for an account whose requests go elsewhere.
const UNTOLD_PAYER: &str = "cagents can't tell who pays for that, so it starts work here only when you choose this account or no plan has room.";

/// A [`Problem`] in the room of an account's figures.
pub(super) fn problem_cell<'a>(problem: Problem) -> Element<'a, Message> {
    let tone: fn(&cosmic::Theme) -> iced::Color = match problem.icon {
        Icon::Warning => design::warning_color,
        Icon::Error => design::destructive_color,
        _ => design::muted_color,
    };
    let glyph: Element<'a, Message> = if problem.busy {
        crate::ui_controls::activity_spinner(
            f32::from(design::COMPACT_ICON_SIZE + 2),
            design::muted_color,
        )
    } else {
        widget::icon(problem.icon.handle())
            .size(design::COMPACT_ICON_SIZE + 2)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                iced::widget::svg::Style {
                    color: Some(tone(theme)),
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
/// it runs out. Without a window, a dash that gives the reason passed for it.
#[allow(clippy::too_many_arguments)]
pub(super) fn meter<'a>(
    window: Result<&UsageWindow, String>,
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
    let window = match window {
        Ok(window) => window,
        Err(reason) => return titled(dash(reason)),
    };
    let figure = usage_figure(window.used, mode);
    let mut percent = design::body(percentage(&figure).to_owned())
        .wrapping(cosmic::iced::widget::text::Wrapping::None);
    if dim {
        percent = percent.class(cosmic::theme::Text::Custom(design::faint_text));
    }
    let now_seconds = unix_seconds(now) as u64;
    let countdown = reset_countdown(window, now);
    // "Running low" (the glyph and the accessible label) goes by the leading
    // window (the main week, or the longest main limit where a provider
    // reports no week). A shorter limit only has its own words in ordinary
    // ink when critical or out. None of it is yellow: nothing here waits for
    // the reader.
    let is_lead = account.is_none_or(|account| {
        account.headline(now).is_some_and(|lead| {
            if !lead.key.is_empty() && !window.key.is_empty() {
                lead.key == window.key
            } else {
                lead.kind == window.kind && lead.label == window.label
            }
        })
    });
    let reset_passed = window.resets_at.is_some_and(|at| at <= unix_seconds(now));
    let low = is_lead
        && !dim
        && account.is_some_and(|account| {
            matches!(
                account.usage_tone(window, now),
                ChipTone::Low | ChipTone::Exhausted
            )
        });
    let may_run_out = is_lead
        && forecast.is_some_and(|forecast| matches!(forecast.verdict, Verdict::MayRunOut { .. }));
    let (warning, running_low) = if is_lead {
        match forecast.map(|forecast| forecast.verdict) {
            Some(Verdict::RunsOut { at, .. }) if at <= now_seconds => {
                (Some("out now".to_owned()), false)
            }
            Some(Verdict::RunsOut { at, .. }) => (
                Some(format!(
                    "out {}",
                    cagents_ui_accounts::forecast::approximate_moment(at, now_seconds)
                )),
                false,
            ),
            Some(Verdict::MayRunOut { .. }) => (Some("may run out".to_owned()), false),
            Some(Verdict::Exhausted { .. }) => (Some("out now".to_owned()), false),
            _ if window.used >= 1.0 && !dim => (Some("out now".to_owned()), false),
            // A forecast that has it last until its reset even at its fastest
            // pace needs no warning. An idle one makes no such promise.
            Some(Verdict::LastsUntilReset { .. }) => (None, false),
            _ => (None, low),
        }
    } else {
        (None, false)
    };
    // When the window resets, which the glyph warns of by itself. A window
    // with no reset to give has only the word.
    let warning = if running_low {
        Some(match &countdown {
            // Beside "out 3h" elsewhere, a bare time would read as one.
            Some(countdown)
                if !narrow && window.resets_at.is_some_and(|at| at > unix_seconds(now)) =>
            {
                format!("resets {countdown}")
            }
            Some(countdown) => countdown.clone(),
            None => "low".to_owned(),
        })
    } else {
        warning.map(|when| match &countdown {
            // A meter that reads empty has said that it is out.
            Some(countdown) if narrow && window.used >= 1.0 => countdown.clone(),
            Some(countdown) if !narrow => format!("{when} · {countdown}"),
            _ => when,
        })
    };
    let end: Element<'a, Message> = match warning {
        // Possible, not expected: stated, and not warned of.
        Some(words) if may_run_out => design::caption(words)
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
        Some(words) => runs_out(
            design::caption(words)
                .class(cosmic::theme::Text::Default)
                .wrapping(cosmic::iced::widget::text::Wrapping::None),
        ),
        None if !is_lead && !account::is_special_allowance(window) && !dim && !reset_passed => {
            let ordinary_allowed = account
                .and_then(|account| account.usage().snapshot.as_ref())
                .and_then(|snapshot| snapshot.ordinary_usage_allowed);
            if window.used >= 1.0 && ordinary_allowed != Some(true) {
                let words = match &countdown {
                    Some(countdown) if !narrow => format!("out · {countdown}"),
                    Some(countdown) => countdown.clone(),
                    None => "out".to_owned(),
                };
                design::caption(words)
                    .class(cosmic::theme::Text::Default)
                    .wrapping(cosmic::iced::widget::text::Wrapping::None)
                    .into()
            } else if window.used > account::CRITICAL_FRACTION {
                design::caption(countdown.unwrap_or_else(|| "low".to_owned()))
                    .class(cosmic::theme::Text::Default)
                    .wrapping(cosmic::iced::widget::text::Wrapping::None)
                    .into()
            } else {
                design::caption(countdown.unwrap_or_default())
                    .class(cosmic::theme::Text::Custom(design::faint_text))
                    .wrapping(cosmic::iced::widget::text::Wrapping::None)
                    .into()
            }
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
    let display_label = account::display_window_label(window);
    let claude_note =
        account.and_then(|account| account::claude_session_note(account.account.provider, window));
    let reset = reset_line(window, now);
    let verdict = forecast.and_then(|forecast| forecast::verdict_words(forecast, now_seconds));
    let label = [
        Some(format!(
            "{}: {}",
            title.unwrap_or(display_label.as_ref()),
            figure.text
        )),
        running_low.then(|| "Running low".to_owned()),
        reset.clone(),
        verdict
            .as_ref()
            .filter(|_| {
                is_lead
                    && matches!(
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
    let mut tip = match (verdict, reset) {
        (Some(verdict), Some(reset)) => format!("{reset}\n{}", verdict.detail),
        (Some(verdict), None) => verdict.detail,
        (None, Some(reset)) => reset,
        (None, None) => display_label.into_owned(),
    };
    if let Some(note) = claude_note {
        tip.push('\n');
        tip.push_str(note);
    }
    crate::interaction::tooltip(crate::ui_controls::labelled(shown, label), tip)
}

/// `figure` without the word that a column under a title has no need of.
fn percentage(figure: &UsageFigure) -> &str {
    figure.text.strip_suffix(" left").unwrap_or(&figure.text)
}

/// `words` about something that runs out, after the glyph that marks them.
fn runs_out<'a>(words: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::row::with_children(vec![
        crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE),
        words.into(),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .into()
}

/// What an account has in extra usage, as a cell.
pub(super) fn credits_cell<'a>(
    account: &AccountState,
    title: Option<&'a str>,
) -> Element<'a, Message> {
    let summary = figures(account)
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
        .unwrap_or_else(|| dash(not_reported(account, "extra usage")));
    match title {
        Some(title) => widget::row::with_children(vec![design::caption(title).into(), summary])
            .spacing(space::S)
            .into(),
        None => summary,
    }
}

pub(super) fn row<'a>(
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
    let failed_check = failed_check(state, account, problem.as_ref());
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
                    if state.registry.automatic(account.account.provider) {
                        "Terminals start here until this account runs out. cagents picks the account for each new chat by what every account has left."
                    } else {
                        "New chats start here while your chosen account can't take them, then return to it."
                    },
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
                    Column::Credits => credits_cell(account, title),
                    column => meter(
                        snapshot
                            .and_then(|snapshot| {
                                window_of(snapshot, column.kind().expect("a meter has a window"))
                            })
                            .ok_or_else(|| {
                                not_reported(
                                    account,
                                    match column {
                                        Column::Session => "5-hour limit",
                                        Column::Weekly => "weekly limit",
                                        Column::Model => "limit for one model",
                                        Column::Credits => "extra usage",
                                    },
                                )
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
                pool_window(snapshot, pool, true)
                    .ok_or_else(|| not_reported(account, &format!("5-hour limit on {pool}"))),
                None,
                layout.stacked.then_some("5-hour"),
                now,
                mode,
                Some(account),
                dim,
                layout.tight_meters(),
            );
            let week = meter(
                pool_window(snapshot, pool, false)
                    .ok_or_else(|| not_reported(account, &format!("weekly limit on {pool}"))),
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
                    widget::column::with_children(vec![name, week, session])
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
                state.short_name(alternative)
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
    // Its login may still pay, so its figures stay.
    if let Some((snapshot, setting)) = snapshot
        .filter(|snapshot| snapshot.payer_unknown())
        .and_then(|snapshot| Some((snapshot, snapshot.key_setting.as_deref()?)))
    {
        lines.push(beneath(crate::interaction::tooltip(
            design::caption(snapshot.off_plan_label())
                .wrapping(cosmic::iced::widget::text::Wrapping::None),
            key_setting_tip(state, account, setting),
        )));
    }
    if let Some((caption, tip)) = from_shell(state, account) {
        lines.push(beneath(crate::interaction::tooltip(
            design::caption(caption)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .width(Length::Fill),
            tip,
        )));
    }
    lines.extend(failed_check);
    if let Some(resets) = app.usage_reset_controls(account) {
        lines.push(beneath(resets.on_surface("accounts").view()));
    }
    widget::column::with_children(lines)
        .width(Length::Fill)
        .into()
}

/// The line beneath `account`'s row that says what failed when it was last
/// checked, where `problem` stands in its figures' place.
fn failed_check<'a>(
    state: &State,
    account: &AccountState,
    problem: Option<&Problem>,
) -> Option<Element<'a, Message>> {
    // A missing CLI is explained once, for the whole group.
    if state.installed.get(&account.account.provider) == Some(&false) {
        return None;
    }
    let now = state.now_ms;
    // A failed check whose figures' place offers Try again needs no second
    // one beside its reason.
    let retry_offered = problem.is_some_and(Problem::offers_retry);
    let said = retry_offered || problem.is_some_and(|problem| problem.busy);
    let caption = failure_caption(account, now, said)?;
    let failure = account.usage().failure.as_deref().unwrap_or_default();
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
    Some(beneath(if retry_offered || refreshing {
        caption
    } else {
        widget::row::with_children(vec![
            caption,
            super::retry_failed_check(account, now).into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into()
    }))
}

/// What a failed check of `account` says beneath its row, in one short
/// line: what failed, whether the figures shown are the last ones, and
/// while a check runs, that it does. Try again, in the figures' place or
/// beside this line, is the way to ask again, so the line does not name it.
///
/// Where the figures' place has `said` that the check failed, or that one is
/// running, the line adds only the cause, if the provider gave one.
pub(super) fn failure_caption(account: &AccountState, now: Millis, said: bool) -> Option<String> {
    let failure = account.usage().failure.as_ref()?;
    let unexplained = [account::claude::USAGE_UNREAD, account::codex::USAGE_UNREAD]
        .contains(&failure.trim_end().trim_end_matches('.'));
    if said && unexplained {
        return None;
    }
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
    let mut parts = vec![if unexplained {
        "Couldn't check usage".to_owned()
    } else if !said || refreshing {
        format!("Check failed: {detail}")
    } else {
        let mut first = detail.chars();
        first
            .next()
            .map(|c| c.to_uppercase().chain(first).collect())
            .unwrap_or_default()
    }];
    if reports_figures(account.account.provider)
        && let Some(snapshot) = figures(account)
    {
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
    if refreshing && !said {
        parts.push("checking again…".to_owned());
    }
    Some(parts.join(" · "))
}

/// `content` beneath a row's first line, in line with its name.
pub(super) fn beneath<'a>(content: Element<'a, Message>) -> Element<'a, Message> {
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

/// [`project_chip`] where `project` starts its new chats on `account`.
fn used_by_project<'a>(
    state: &State,
    account: &AccountState,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
) -> Option<Element<'a, Message>> {
    let (_, name, repository) = project?;
    state
        .registry
        .is_project_default(repository, &account.account)
        .then(|| project_chip(name))
}

/// A chip beside an account's name saying the selected project starts its
/// new chats on it, whatever the provider's own choice is.
pub(super) fn project_chip<'a>(project: &'a str) -> Element<'a, Message> {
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

pub(super) const NAME_TAKEN: &str =
    "Another account already has this name. Choose a different one.";

pub(super) fn account_cell<'a>(
    app: &'a Cagents,
    account: &'a AccountState,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    let now = state.now_ms;
    // A login whose records disagree is listed by the address it reports,
    // and the other one beneath it. Under its provider's heading, drop the
    // repeated provider prefix.
    let row_name = state.short_name_with_dispute(account, false);
    let renaming = state
        .table
        .rename
        .as_ref()
        .filter(|(id, _)| id == &account.id);
    let name: Element<'a, Message> = match renaming {
        Some((id, draft)) => {
            let shown = state.display_name(account);
            let label = format!("Name for {shown}");
            let field = crate::ui_controls::field::text(shown, draft.as_str())
                .name(label)
                .secure(state.address_display.text(draft) != draft.as_str())
                .id(rename_id())
                .on_input(|text| Message::AccountUi(Action::RenameInput(text)))
                .on_submit(|_| Message::AccountUi(Action::RenameCommit))
                .width(Length::Fill);
            // The caption beneath changes as the name is typed, where a
            // screen reader hears only the typing.
            let taken = state.name_taken(id, draft).then(|| NAME_TAKEN.to_owned());
            widget::row::with_children(vec![
                field.into(),
                crate::interaction::said(widget::Id::new("accounts.rename.taken"), taken),
            ])
            .width(Length::Fill)
            .into()
        }
        None => crate::ui_controls::fade_text(row_name.clone()).into(),
    };
    let mut marks: Vec<Element<'a, Message>> = Vec::new();
    if renaming.is_none() {
        marks.extend(used_by_project(state, account, project));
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
    // Figures keep themselves current; ones that no longer are, drawn faint,
    // say how old they are. A failed check says so beneath the row instead.
    if account.usage().failure.is_none()
        && let Some(observed) = figures(account)
            .and_then(|snapshot| old_since(snapshot, now))
            .and_then(crate::ui_controls::recorded_ms)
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
                let abbreviated = crate::ui_controls::display_path(&home);
                format!("Linked home: {}", state.address_display.path(&abbreviated))
            })
    };
    if let Some((id, draft)) = renaming {
        subtitle = vec![if state.name_taken(id, draft) {
            NAME_TAKEN.into()
        } else {
            "Enter to save, Escape to cancel. Leave empty for the default name.".into()
        }];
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
pub(super) fn unreported_list<'a>(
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
                let renaming = state
                    .table
                    .rename
                    .as_ref()
                    .is_some_and(|(id, _)| *id == account.id);
                let problem = problem(state, account, now);
                let failed_check = failed_check(state, account, problem.as_ref());
                let (words, cells, height) = if renaming {
                    (account_cell(app, account, project), Vec::new(), ROW_HEIGHT)
                } else {
                    let (words, state_words) =
                        unreported_words(state, account, problem, several, layout, project);
                    let cells = state_words
                        .map(|words| (layout.meters_width(), words))
                        .into_iter()
                        .collect();
                    (words, cells, AUTOMATIC_ROW_HEIGHT)
                };
                let line = line(
                    widget::icon(crate::ui_controls::provider_icon(provider))
                        .size(design::ROW_ICON_SIZE)
                        .into(),
                    words,
                    cells,
                    actions(app, account, project, Some(provider)),
                    ACTIONS_WIDTH,
                    height,
                );
                widget::column::with_children(std::iter::once(line).chain(failed_check))
                    .width(Length::Fill)
                    .into()
            })
        })
        .collect();
    (!lines.is_empty()).then(|| card(lines))
}

/// What a line of [`unreported_list`] says of its account: the provider,
/// which has no heading here, with the account's name where it was given one
/// or there are several, and what stands in its figures' place. The latter is
/// apart in a wide list, where it goes in the meters' room.
fn unreported_words<'a>(
    state: &State,
    account: &AccountState,
    problem: Option<Problem>,
    several: bool,
    layout: &Layout,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
) -> (Element<'a, Message>, Option<Element<'a, Message>>) {
    let provider = account.account.provider;
    let name = if several || state.registry.label(&account.account).is_some() {
        format!("{} · {}", provider.label(), state.short_name(account))
    } else {
        provider.label().to_owned()
    };
    let used = used_by_project(state, account, project);
    let state_words: Element<'a, Message> = match problem {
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
    // A long name gives way to what follows it, the remedy above all.
    let name = crate::ui_controls::fade_text(name);
    let name = match used {
        Some(used) => crate::ui_controls::trailing(name, used, space::S),
        None => name.into(),
    };
    if layout.stacked {
        let words = widget::column::with_children(vec![name, state_words])
            .spacing(1)
            .into();
        (words, None)
    } else {
        (name, Some(state_words))
    }
}

/// Room for Restore at an archived account's end.
const RESTORE_WIDTH: f32 = 96.0;

/// An archived account: its name, last known login and home, and the way to
/// list it again.
pub(super) fn archived_row<'a>(
    state: &'a State,
    account: &'a AccountState,
) -> Element<'a, Message> {
    use crate::account::registry::ArchiveState;

    let name = state.display_name(account);
    let archive = account
        .account
        .registry_key()
        .and_then(|key| state.registry.archive_state(key));
    let mut details: Vec<String> = Vec::new();
    if archive == Some(ArchiveState::SignedOut) {
        details.push("Signed out".into());
    }
    if let Some(email) = account.email(&state.registry) {
        let email = state.display_address(email);
        if email != name {
            details.push(email.into_owned());
        }
    }
    if let Some(home) = account.account.resolved_home() {
        details.push(
            state
                .display_home_path(&home.to_string_lossy())
                .into_owned(),
        );
    }
    // A sign-out that was interrupted is finished from here.
    if archive == Some(ArchiveState::SignOutPending) {
        details.insert(0, "Not signed out yet".into());
    }
    let finish = archive == Some(ArchiveState::SignOutPending);
    let blocked = match archive {
        _ if state.removing.contains(&account.id) => Some("Being signed out"),
        // Another device changes only its own record of a sign-out.
        Some(ArchiveState::SignedOut) if crate::device::is_remote() => {
            Some("Signed out on that device, so restore it there")
        }
        _ => None,
    };
    let (label, press) = if finish {
        ("Sign out", Action::RemoveConfirm(account.id.clone()))
    } else {
        ("Restore", Action::Unarchive(account.id.clone()))
    };
    let restore = crate::ui_controls::button::secondary(label)
        .name(format!("{label} {name}"))
        .on_press_maybe(blocked.is_none().then(|| Message::AccountUi(press)));
    let restore = match blocked {
        Some(reason) => restore.disabled_reason(reason),
        None => restore,
    };
    line(
        widget::icon(crate::ui_controls::provider_icon(account.account.provider))
            .size(design::ROW_ICON_SIZE)
            .into(),
        widget::column::with_children(vec![
            crate::ui_controls::fade_text(name).into(),
            crate::ui_controls::FadeText::caption(details.join(" · ")).into(),
        ])
        .spacing(1)
        .into(),
        Vec::new(),
        restore.into(),
        RESTORE_WIDTH,
        ROW_HEIGHT,
    )
}

/// How tall a provider's pooled chart is, axis labels included.
pub(super) const POOL_CHART_HEIGHT: f32 = 184.0;

/// What a provider's accounts have left this week together, where there are
/// several measured: one account's row already says it.
pub(super) fn pool_left(app: &Cagents, provider: Provider) -> Option<UsageFigure> {
    let forecast = app.account_ui.forecasts.providers.get(&provider)?;
    several_measured(forecast).then(|| {
        usage_figure(
            1.0 - forecast.pool.left as f32,
            app.settings.account_usage_display,
        )
    })
}

/// Whether more than one account counts toward `forecast`, which names its
/// unmeasured ones too.
fn several_measured(forecast: &forecast::ProviderForecast) -> bool {
    forecast
        .accounts
        .len()
        .saturating_sub(forecast.pool.unmeasured)
        > 1
}

/// What runs out first of a provider's accounts, where that is near, for a
/// heading whose accounts are folded away.
pub(super) fn runs_out_first<'a>(
    state: &State,
    provider: Provider,
) -> Option<Element<'a, Message>> {
    let forecast = state.forecasts.providers.get(&provider)?;
    let now = unix_seconds(state.now_ms) as u64;
    let verdict = forecast::pool_outlook(forecast, now, |id| {
        state.account(id).map(|account| state.name(account, false))
    })
    .filter(|outlook| outlook.warning)?
    .verdict?;
    Some(runs_out(
        crate::ui_controls::FadeText::caption(verdict).class(cosmic::theme::Text::Default),
    ))
}

/// How fast a provider's accounts drain together, and the chart of what they
/// have `left`, which it leads with where no row beneath says it. Shown above
/// the accounts while the heading's history control is on and there is
/// something to chart, as [`Cagents::shows_usage_history`] says.
pub(super) fn pool_summary<'a>(
    app: &'a Cagents,
    provider: Provider,
    left: Option<UsageFigure>,
) -> Option<Element<'a, Message>> {
    let state = &app.account_ui;
    let forecast = state.forecasts.providers.get(&provider)?;
    let now = unix_seconds(state.now_ms) as u64;
    let outlook = forecast::pool_outlook(forecast, now, |id| {
        state.account(id).map(|account| state.name(account, false))
    });
    let mut headline: Vec<Element<'a, Message>> = Vec::new();
    if let Some(figure) = left {
        headline.push(
            design::heading(figure.text)
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    // Where there is no chart, its place says that the history has yet to
    // fill in, so the pace isn't said to wait for it as well.
    if let Some(pace) = outlook.and_then(|outlook| outlook.pace)
        && (forecast.chart.is_some() || forecast.pace.is_some())
    {
        headline.push(crate::ui_controls::FadeText::caption(pace).into());
    }
    // Older readings may fall within the other range.
    headline.push(iced::widget::Space::new().width(Length::Fill).into());
    headline.push(chart_range(state.table.range));
    let mut parts: Vec<Element<'a, Message>> = vec![
        widget::row::with_children(headline)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into(),
    ];
    match &forecast.chart {
        Some(chart) => parts.push(
            widget::container(crate::ui_controls::usage_chart(
                chart.clone(),
                POOL_CHART_HEIGHT,
            ))
            .padding([space::S, 0.0, 0.0, 0.0])
            .into(),
        ),
        // A longer range has some, or nothing of this would show.
        None => parts.push(
            design::caption(format!(
                "Nothing from the last {} days",
                state.forecasts.range.days(),
            ))
            .into(),
        ),
    }
    Some(
        widget::container(widget::column::with_children(parts).spacing(space::S))
            .padding([space::M, space::L])
            .width(Length::Fill)
            .into(),
    )
}

/// How far back and ahead the pooled charts reach, to pick from.
pub(super) fn chart_range<'a>(range: forecast::ChartRange) -> Element<'a, Message> {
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
pub(super) fn stale(account: &AccountState, now: Millis) -> bool {
    account.usage().failure.is_some()
        || figures(account).is_some_and(|snapshot| old_since(snapshot, now).is_some())
}

pub(super) fn actions<'a>(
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
        crate::ui_controls::icon_button(
            Icon::More,
            format!("Actions for {}", state.display_name(account)),
        )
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
pub(super) fn in_use_warning<'a>(cards: usize, linked: bool) -> Element<'a, Message> {
    match cards {
        0 => iced::widget::Space::new().into(),
        count => design::caption(if linked {
            format!(
                "{count} open {} this home. It can't be removed while in use.",
                if count == 1 { "pane uses" } else { "panes use" }
            )
        } else {
            let (panes, them) = if count == 1 {
                ("pane uses", "it")
            } else {
                ("panes use", "them")
            };
            format!("{count} open {panes} this account. Close {them} first.")
        })
        .wrapping(cosmic::iced::widget::text::Wrapping::Word)
        .into(),
    }
}

/// Says which new chats use the account being removed or forgotten, and what
/// they will use instead.
fn default_warning<'a>(
    state: &'a State,
    account: &'a AccountState,
    project: Option<(&'a str, &'a Path)>,
) -> Option<Element<'a, Message>> {
    let provider = account.account.provider;
    let is_default =
        !state.registry.automatic(provider) && state.registry.is_default(&account.account);
    let current_project = project
        .filter(|(_, repo)| state.registry.is_project_default(repo, &account.account))
        .map(|(name, _)| name);
    let total_projects = state.registry.project_default_count(&account.account);
    let other_projects = total_projects.saturating_sub(usize::from(current_project.is_some()));
    if !is_default && total_projects == 0 {
        return None;
    }
    let scope = (current_project.is_some() || other_projects > 0).then(|| {
        match (current_project, other_projects) {
            (Some(name), 0) => name.to_owned(),
            (Some(name), 1) => format!("{name} and 1 other project"),
            (Some(name), count) => format!("{name} and {count} other projects"),
            (None, 1) => "1 project".to_owned(),
            (None, count) => format!("{count} projects"),
        }
    });
    let warning = if is_default {
        let remaining: Vec<&AccountState> = state
            .of(provider)
            .filter(|other| other.id != account.id && !other.account.is_brokered())
            .collect();
        let next = match remaining.as_slice() {
            [only] => format!(" They will use {} instead.", state.referred_name(only)),
            [] => String::new(),
            _ => " They will go back to Auto, which picks one of your other accounts.".to_owned(),
        };
        let also = scope
            .map(|scope| format!(", and {scope} is set to it"))
            .unwrap_or_default();
        format!(
            "New {} chats use this account{also}.{next}",
            provider.label()
        )
    } else {
        let scope = scope?;
        format!(
            "New chats in {scope} use this account. They will start where those of your other projects do instead."
        )
    };
    Some(
        design::caption(warning)
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .into(),
    )
}

/// Where the saved chats of a managed account being removed go.
fn saved_chats<'a>(state: &'a State, account: &'a AccountState) -> Element<'a, Message> {
    let caption = |text: String| -> Element<'a, Message> {
        design::caption(text)
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .into()
    };
    let count = match &state.table.confirm_chats {
        SavedChats::Counting => return caption("Counting its saved chats…".into()),
        SavedChats::Unavailable(reason) => {
            let reason = reason.trim().trim_end_matches('.');
            let message = if reason.is_empty() {
                "Its saved chats couldn't be counted. They stay with it.".to_owned()
            } else {
                format!("Its saved chats couldn't be counted: {reason}. They stay with it.")
            };
            return caption(message);
        }
        SavedChats::Counted(0) => return caption("It has no saved chats.".into()),
        SavedChats::Counted(count) => *count,
    };
    let chats = if count == 1 {
        "1 saved chat".to_owned()
    } else {
        format!("{count} saved chats")
    };
    let choices: Vec<_> = state.copy_targets(account).collect();
    let chosen = state.table.confirm_copy_to.as_ref();
    if choices.is_empty() && chosen.is_none() {
        return caption(format!(
            "Its {chats} {} with it, and can't go on until you restore it.",
            if count == 1 { "stays" } else { "stay" }
        ));
    }
    let choice = |label: String, target: Option<AccountId>| -> Element<'a, Message> {
        let press = Message::AccountUi(Action::RemoveCopyTo(target.clone()));
        let mark = if chosen == target.as_ref() {
            crate::ui_controls::Choice::Chosen
        } else {
            crate::ui_controls::Choice::Off
        };
        widget::row::with_children(vec![
            crate::ui_controls::choice_radio(mark, label.clone(), Some(press.clone())),
            widget::mouse_area(
                widget::container(crate::ui_controls::fade_text(label)).width(Length::Fill),
            )
            .on_press(press)
            .into(),
        ])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into()
    };
    let mut rows = vec![
        caption(format!(
            "It has {chats}. To go on with them, copy them to another account."
        )),
        choice("Leave them with it".into(), None),
    ];
    rows.extend(choices.iter().map(|target| {
        choice(
            format!("Copy to {}", state.referred_name(target)),
            Some(target.id.clone()),
        )
    }));
    if let Some(target) = choices.iter().find(|target| Some(&target.id) == chosen) {
        rows.push(caption(format!(
            "Close the chats and terminals that use {} first, plain shells too.",
            state.referred_name(target)
        )));
    } else if chosen.is_some() {
        rows.push(caption(
            "The account you chose is gone. Choose again.".into(),
        ));
    }
    widget::column::with_children(rows)
        .spacing(space::XXS)
        .into()
}

/// The answers of the question whether to delete `account`'s own settings.
pub(in crate::app) fn own_settings_cancel_id(account: &AccountId) -> widget::Id {
    widget::Id::new(format!("account-own-settings/{account}/cancel"))
}

pub(in crate::app) fn own_settings_confirm_id(account: &AccountId) -> widget::Id {
    widget::Id::new(format!("account-own-settings/{account}/confirm"))
}

/// The menu item that asks it, where the keyboard returns.
pub(in crate::app) fn own_settings_item_id(account: &AccountId) -> widget::Id {
    widget::Id::new(format!("account-own-settings/{account}/toggle"))
}

pub(super) fn menu<'a>(
    app: &'a Cagents,
    account: &'a AccountState,
    project: Option<(crate::model::ProjectId, &'a str, &'a Path)>,
    turn_off: Option<Provider>,
) -> Element<'a, Message> {
    let state = &app.account_ui;
    let action = |action| Message::AccountUi(action);
    let id = &account.id;
    let content: Element<'a, Message> = if state.table.confirm_remove.as_ref() == Some(id) {
        let forget = account.account.can_forget();
        // The account chosen for the chats may have gone meanwhile. Leaving
        // them instead is for the person to choose.
        let settled = state.table.confirm_copy_to.as_ref().is_none_or(|chosen| {
            state
                .copy_targets(account)
                .any(|target| target.id == *chosen)
        });
        let mut rows = vec![
            design::body(if forget {
                format!("Forget {}?", state.display_name(account))
            } else {
                format!("Remove {}?", state.display_name(account))
            })
            .into(),
            design::caption(if forget {
                format!(
                    "This only removes the {} from cagents. Its login, sessions and files stay where they are.",
                    forget_noun(&account.account)
                )
            } else {
                format!(
                    "It is signed out and moves to Archived. Its files stay on {} computer, where you can restore it and sign in again.",
                    if crate::device::is_remote() { "that" } else { "this" }
                )
            })
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .into(),
        ];
        if let Some(warning) = default_warning(
            state,
            account,
            project.map(|(_, name, repository)| (name, repository)),
        ) {
            rows.push(warning);
        }
        if !forget {
            rows.push(saved_chats(state, account));
        }
        rows.push(in_use_warning(state.table.confirm_in_use, forget));
        rows.push(
            widget::row::with_children(vec![
                iced::widget::Space::new().width(Length::Fill).into(),
                crate::ui_controls::button::secondary("Cancel")
                    .id(forget_cancel_id(id))
                    .on_press(action(Action::RemoveCancel))
                    .into(),
                crate::ui_controls::button::destructive(if forget {
                    forget_label(&account.account)
                } else {
                    "Remove account"
                })
                .id(forget_confirm_id(id))
                .on_press_maybe(
                    (forget || (settled && state.table.confirm_chats != SavedChats::Counting))
                        .then(|| action(Action::RemoveConfirm(id.clone()))),
                )
                .into(),
            ])
            .spacing(space::S)
            .into(),
        );
        let question = widget::column::with_children(rows)
            .spacing(space::S)
            .padding(space::S);
        crate::app::dialog_ui::inline_question(
            crate::app::dialog_ui::Question::ForgetHome,
            question,
        )
    } else if state.table.confirm_shared.as_ref() == Some(id) {
        crate::app::dialog_ui::inline_question(
            crate::app::dialog_ui::Question::DeleteOwnSettings,
            widget::column::with_children(vec![
                design::body("Use the shared Codex settings?").into(),
                design::caption("This account's own settings differ and will be deleted.")
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
                widget::row::with_children(vec![
                    iced::widget::Space::new().width(Length::Fill).into(),
                    crate::ui_controls::button::secondary("Cancel")
                        .id(own_settings_cancel_id(id))
                        .on_press(action(Action::OwnSettingsCancel))
                        .into(),
                    crate::ui_controls::button::destructive("Delete own settings")
                        .id(own_settings_confirm_id(id))
                        .on_press(action(Action::OwnSettingsDiscard(id.clone())))
                        .into(),
                ])
                .spacing(space::S)
                .into(),
            ])
            .spacing(space::S)
            .padding(space::S),
        )
    } else {
        let binds_shells = account::home_variable(account.account.provider).is_some();
        // The menu's sections: where new chats start, the account itself,
        // and leaving it.
        let mut choose: Vec<Element<'a, Message>> = Vec::new();
        let mut manage: Vec<Element<'a, Message>> = Vec::new();
        let mut leave: Vec<Element<'a, Message>> = Vec::new();
        // While cagents chooses the account, the one it starts on can still
        // be chosen, to start on it first.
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
                Icon::Edit,
                "Rename",
                "",
                action(Action::Rename(id.clone())),
            )
            .into(),
        );
        // `None` until the device has answered, a moment after the menu opens,
        // and `Some(None)` from one too old to say, which can't change it.
        let own_settings = state
            .table
            .own_settings
            .as_ref()
            .filter(|(read, _)| read == id)
            .map(|(_, settings)| settings);
        if own_settings_key(&account.account).is_some() && own_settings != Some(&None) {
            let own = own_settings.copied().flatten().map(|settings| settings.own);
            let press = action(Action::OwnSettings(id.clone(), own != Some(true)));
            manage.push(
                crate::ui_controls::popover_choice(
                    Icon::Settings,
                    "Own settings",
                    "",
                    own == Some(true),
                    press.clone(),
                )
                .id(own_settings_item_id(id))
                .on_press_maybe(own.map(|_| press))
                .into(),
            );
        }
        // Codex deletes a stored key as its sign-in starts, finished or not.
        let replaces_key = account.account.provider == Provider::Codex
            && account
                .usage()
                .identity
                .as_ref()
                .is_some_and(|identity| identity.email.is_none());
        manage.push(
            crate::ui_controls::popover_item(
                Icon::Terminal,
                "Sign in again",
                if replaces_key {
                    "Replaces the API key or cloud login Codex uses now"
                } else {
                    "Opens a terminal to sign in from"
                },
                action(Action::SignIn(id.clone())),
            )
            .into(),
        );
        if account.account.provider == Provider::Codex && !crate::device::is_remote() {
            manage.push(
                crate::ui_controls::popover_item(
                    Icon::Terminal,
                    "Sign in again with a code",
                    if replaces_key {
                        "Replaces the API key or cloud login Codex uses now"
                    } else {
                        "Without a local browser callback"
                    },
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
                        format!("Keep {}. This one moves to Archived with its login, files and saved sessions.", state.display_name(retained)),
                        action(Action::ArchiveDuplicate(id.clone())),
                    )
                    .into(),
                );
            }
            leave.push(
                crate::ui_controls::popover_item(
                    Icon::Delete,
                    if account.account.can_forget() {
                        forget_label(&account.account).to_owned()
                    } else {
                        "Remove account".to_owned()
                    },
                    String::new(),
                    action(Action::Remove(id.clone())),
                )
                .id(forget_item_id(id))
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
    widget::container(content)
        .id(open_menu_id())
        .width(300)
        .into()
}

/// The key of a Codex account whose home cagents made, which can read the
/// shared `config.toml` or have one of its own.
pub(in crate::app) fn own_settings_key(account: &Account) -> Option<uuid::Uuid> {
    account
        .registry_key()
        .filter(|_| account.provider == Provider::Codex && !account.is_linked())
}

/// What forgetting `account` removes from cagents: a linked home, or, for an
/// account cagents made, the account.
pub(super) fn forget_noun(account: &Account) -> &'static str {
    if account.is_linked() {
        "home"
    } else {
        "account"
    }
}

pub(super) fn forget_label(account: &Account) -> &'static str {
    if account.is_linked() {
        "Forget home"
    } else {
        "Forget account"
    }
}

/// What a pending sign-in's row says it is waiting for.
pub(super) fn login_caption(login: &Login) -> &'static str {
    match login.phase {
        // Its home has been asked already, so the terminal has ended and
        // there is nothing left to finish in it: the wait is for the next ask.
        LoginPhase::Waiting if login.attempts > 0 => "Checking which account signed in…",
        LoginPhase::Waiting => "Finish in the terminal. Closing it cancels.",
        LoginPhase::Verifying => "Checking which account signed in…",
        LoginPhase::Settling | LoginPhase::SaveWaiting => "Saving…",
        LoginPhase::Unfinished => "The sign-in didn't finish. Try again from its tab.",
        LoginPhase::Unconfirmed => "Couldn't check which account signed in.",
        LoginPhase::SaveFailed => "The account couldn't be saved.",
        LoginPhase::Discarding | LoginPhase::DiscardWaiting => "Discarding…",
        LoginPhase::CallbackBlocked => account::login::PORT_BUSY,
        LoginPhase::PreparingCode(_) => "Preparing a code sign-in…",
        LoginPhase::CodeStarted => "Code sign-in started.",
        LoginPhase::DiscardFailed => "The unfinished sign-in could not be discarded.",
    }
}

const USE_CODE: &str = "Use a code instead";

/// Room for a pending sign-in's Try again and Dismiss.
const LOGIN_ACTIONS_WIDTH: f32 = 120.0;
/// Room for Use a code instead and Dismiss.
const LOGIN_CODE_ACTIONS_WIDTH: f32 = 192.0;

/// The row of a sign-in that isn't an account yet. One that waits on Codex's
/// page `by_browser` can go on with a code, on whichever computer has one.
pub(super) fn login_row<'a>(login: &'a Login, by_browser: bool) -> Element<'a, Message> {
    let phase = login_caption(login);
    let glyph: Element<'a, Message> = match login.phase {
        LoginPhase::CodeStarted => widget::icon(Icon::Terminal.handle())
            .size(design::ROW_ICON_SIZE)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                iced::widget::svg::Style {
                    color: Some(design::muted_icon_color(theme)),
                }
            })))
            .into(),
        LoginPhase::SaveFailed | LoginPhase::DiscardFailed => widget::icon(Icon::Error.handle())
            .size(design::ROW_ICON_SIZE)
            .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                iced::widget::svg::Style {
                    color: Some(design::destructive_color(theme)),
                }
            })))
            .into(),
        LoginPhase::Unfinished | LoginPhase::Unconfirmed | LoginPhase::CallbackBlocked => {
            widget::icon(Icon::Warning.handle())
                .size(design::ROW_ICON_SIZE)
                .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(|theme| {
                    iced::widget::svg::Style {
                        color: Some(design::warning_color(theme)),
                    }
                })))
                .into()
        }
        _ => crate::ui_controls::activity_spinner(
            f32::from(design::ROW_ICON_SIZE),
            design::accent_color,
        ),
    };
    // The sign-in goes on, or stops, with the keyboard in its terminal or a
    // menu. One that couldn't be discarded has a notice, which says so.
    let region = widget::Id::new(format!("accounts.sign-in.{}", login.key));
    let words = (login.phase != LoginPhase::DiscardFailed).then(|| phase.to_owned());
    let said = if login.phase == LoginPhase::CallbackBlocked {
        crate::interaction::said(region, words)
    } else {
        crate::interaction::said_on_change(region, words)
    };
    let account = widget::column::with_children(vec![
        design::body(format!("New {} account", login.provider.label())).into(),
        widget::row::with_children(vec![
            crate::interaction::tooltip(crate::ui_controls::FadeText::caption(phase), phase),
            said,
        ])
        .into(),
    ])
    .spacing(1)
    .width(Length::Fill)
    .into();
    let cancel = || Message::AccountUi(Action::CancelLogin(login.key));
    let offers_code = by_browser && login.can_use_code();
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
        // Keep Dismiss in place when the code is disabled under the pointer.
        widget::row::with_children(vec![
            crate::ui_controls::button::quiet(USE_CODE)
                .on_press_maybe(use_code)
                .into(),
            crate::ui_controls::icon_button(Icon::Close, "Dismiss failed sign-in")
                .compact()
                .on_press(cancel())
                .into(),
        ])
        .align_y(Alignment::Center)
        .into()
    } else if login.phase == LoginPhase::DiscardFailed {
        crate::ui_controls::icon_button(Icon::Refresh, "Retry discard")
            .compact()
            .on_press(cancel())
            .into()
    } else if matches!(
        login.phase,
        LoginPhase::Unconfirmed | LoginPhase::SaveFailed
    ) {
        widget::row::with_children(vec![
            crate::ui_controls::button::quiet("Try again")
                .on_press(Message::AccountUi(Action::CheckLogin(login.key)))
                .into(),
            crate::ui_controls::icon_button(Icon::Close, "Leave it for later")
                .compact()
                .on_press(cancel())
                .into(),
        ])
        .align_y(Alignment::Center)
        .into()
    } else if matches!(login.phase, LoginPhase::Waiting | LoginPhase::Unfinished) {
        let use_code = offers_code.then(|| {
            crate::ui_controls::button::quiet(USE_CODE)
                .on_press(Message::AccountUi(Action::UseCodeInstead(login.key)))
                .into()
        });
        let cancel = crate::ui_controls::icon_button(Icon::Close, "Cancel sign-in")
            .compact()
            .on_press(cancel())
            .into();
        widget::row::with_children(use_code.into_iter().chain([cancel]))
            .align_y(Alignment::Center)
            .into()
    } else {
        iced::widget::Space::new().into()
    };
    line(
        glyph,
        account,
        Vec::new(),
        action,
        if offers_code || login.phase.can_dismiss_blocked() {
            LOGIN_CODE_ACTIONS_WIDTH
        } else {
            LOGIN_ACTIONS_WIDTH
        },
        ROW_HEIGHT,
    )
}
