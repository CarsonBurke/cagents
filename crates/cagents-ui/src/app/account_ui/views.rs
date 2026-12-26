//! An account's details, in the popup and the pane, and the Accounts pane.

use super::*;

impl Cagents {
    /// Everything known about one account: the popover's content.
    pub(super) fn account_details<'a>(
        &'a self,
        account: &'a AccountState,
        now: Millis,
        placement: Placement,
    ) -> Element<'a, Message> {
        let spacing = space::S;
        let mut rows: Vec<Element<'a, Message>> = vec![self.account_header(account, placement)];
        if let Some(conflict) = self.account_ui.login_conflict(account) {
            rows.push(
                design::body(conflict.label())
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .into(),
            );
            rows.push(
                design::caption(conflict.detail())
                    .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
                    .into(),
            );
            let sign_in = match &conflict {
                LoginConflict::Changed { added_as, .. } => Some(format!("Sign in as {added_as}")),
                LoginConflict::Disputed { .. }
                | LoginConflict::Contradicted {
                    because: Contradiction::SeparateAllowances,
                    ..
                } => Some("Sign in again".to_owned()),
                _ => None,
            };
            if let Some(sign_in) = sign_in {
                rows.push(
                    crate::ui_controls::button::secondary(sign_in)
                        .on_press_maybe(
                            (!self.account_sign_in_running(&account.account))
                                .then(|| Message::AccountUi(Action::SignIn(account.id.clone()))),
                        )
                        .into(),
                );
            }
            rows.push(
                crate::ui_controls::button::secondary("Open Accounts")
                    .on_press(Message::AccountUi(Action::OpenPane))
                    .into(),
            );
        }
        if let Some(action) = self.account_ui.reported_login_action(account) {
            rows.push(
                crate::ui_controls::button::secondary(
                    self.account_ui.reported_login_label(account),
                )
                .on_press(Message::AccountUi(action))
                .into(),
            );
        }
        let sign_in = |label: &'static str| {
            crate::ui_controls::button::primary(label)
                .on_press_maybe(
                    (!self.account_sign_in_running(&account.account))
                        .then(|| Message::AccountUi(Action::SignIn(account.id.clone()))),
                )
                .into()
        };
        match &account.usage().snapshot {
            None if account.usage().failure.is_none() => {
                rows.push(design::caption("Checking usage…").into());
            }
            // No check of an ACP agent's sign-in has answered, so whether it
            // is signed in is unknown, and signing in is a way forward
            // whatever the failure was - except an agent that is not there.
            None if account.account.provider.speaks_acp()
                && !account.account.is_brokered()
                && self.account_ui.installed.get(&account.account.provider) != Some(&false) =>
            {
                rows.push(
                    design::caption(format!(
                        "cagents could not check whether {} is signed in. Sign in if it is not.",
                        account.name()
                    ))
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
                );
                rows.push(sign_in("Sign in"));
            }
            None => {}
            Some(snapshot) => match snapshot.status {
                UsageStatus::NeedsLogin => {
                    rows.push(
                        design::body("Signed out")
                            .class(cosmic::theme::Text::Custom(design::warning_text))
                            .into(),
                    );
                    rows.push(
                        design::caption(format!(
                            "{} no longer has a working login. Sign in again to see this account's usage.",
                            account.name()
                        ))
                        .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                        .into(),
                    );
                    rows.push(sign_in("Sign in"));
                }
                UsageStatus::Unavailable => {
                    rows.push(
                        design::caption(
                            snapshot
                                .detail
                                .clone()
                                .unwrap_or_else(|| "No usage is reported for this account".into()),
                        )
                        .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                        .into(),
                    );
                }
                UsageStatus::Ok | UsageStatus::Warning | UsageStatus::Limited => {
                    rows.extend(snapshot.ordered_windows().into_iter().map(|window| {
                        usage_window_row(
                            account.account.provider,
                            window,
                            now,
                            account.usage_tone(window, now),
                            self.settings.account_usage_display,
                        )
                    }));
                    if let Some(chart) = self
                        .account_ui
                        .forecasts
                        .accounts
                        .get(&account.id)
                        .and_then(|forecast| forecast.chart.clone())
                    {
                        rows.push(crate::ui_controls::usage_chart(chart, POPOVER_CHART_HEIGHT));
                    }
                    if let Some(weekly) = self
                        .account_ui
                        .forecasts
                        .accounts
                        .get(&account.id)
                        .and_then(|forecast| forecast.weekly.as_ref())
                    {
                        if self.account_ui.forecasts.history_unavailable
                            && matches!(
                                weekly.verdict,
                                cagents_ui_accounts::forecast::Verdict::Unknown { .. }
                            )
                        {
                            rows.push(
                                design::caption("Usage history isn't available from this device.")
                                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                                    .into(),
                            );
                        } else if let Some(words) =
                            forecast::verdict_words(weekly, unix_seconds(now) as u64)
                        {
                            let mut line = design::caption(words.line)
                                .wrapping(cosmic::iced::widget::text::Wrapping::Word);
                            if words.warning {
                                line =
                                    line.class(cosmic::theme::Text::Custom(design::warning_text));
                            }
                            rows.push(line.into());
                        }
                    }
                    if snapshot.windows.is_empty() {
                        rows.push(
                            if let Some(reason) = unread_limits(account.account.provider, snapshot)
                            {
                                design::caption(reason)
                                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                                    .into()
                            } else if account::reports_usage_limits(account.account.provider) {
                                design::caption("No usage limits are reported for this account.")
                                    .into()
                            } else {
                                // It has limits all the same; what is known is
                                // what its own check said, such as a login with
                                // no allowance at all.
                                let limited = snapshot.status == UsageStatus::Limited;
                                design::caption(snapshot.detail.clone().unwrap_or_else(|| {
                                    format!("{} does not report its usage limits.", account.name())
                                }))
                                .class(if limited {
                                    cosmic::theme::Text::Custom(design::warning_text)
                                } else {
                                    cosmic::theme::Text::Default
                                })
                                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                                .into()
                            },
                        );
                    }
                    if let Some(credits) = &snapshot.credits {
                        rows.push(
                            widget::row::with_children(vec![
                                design::body("Extra usage").width(Length::Fill).into(),
                                design::caption(credits.summary())
                                    .class(cosmic::theme::Text::Default)
                                    .into(),
                            ])
                            .spacing(space::S)
                            .align_y(Alignment::Center)
                            .into(),
                        );
                    }
                    if let Some(bar_choices) = self.bar_choices_section(account, snapshot) {
                        rows.push(design::horizontal_rule());
                        rows.push(bar_choices);
                    }
                }
            },
        }
        if let Some(resets) = self.usage_reset_controls(account) {
            rows.push(resets.on_surface("popover").view());
        }
        // The figures keep themselves current, so the footer only says how
        // old they are and whether a check is under way; a failed check
        // offers the one way to ask again.
        let checking = account.schedule().in_flight(now) || account.queued.is_some();
        let mut footer: Vec<Element<'a, Message>> = Vec::new();
        if let Some(origin) = self.account_details_origin(account) {
            footer.push(
                design::caption(origin)
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
            );
        }
        if let Some(snapshot) = &account.usage().snapshot {
            let ago = crate::ui_controls::recorded_ms(snapshot.observed_at).map_or_else(
                || "at an unknown time".to_owned(),
                |at| {
                    crate::ui_controls::Calendar::at_unix_ms(now)
                        .recent(at)
                        .in_sentence()
                },
            );
            // How old the reading is says what the reader needs; a reading
            // shared by the daemon or another window is as good as this
            // window's own, so where it came from goes unsaid.
            let source = match snapshot.source {
                UsageSource::Probe | UsageSource::Cache => "",
                UsageSource::Live => " · from a running chat",
                UsageSource::Recorded => " · as Omp recorded it",
            };
            let checking = if checking { " · checking…" } else { "" };
            let updated = format!("Updated {ago}{source}{checking}");
            footer.push(design::caption(updated).into());
        }
        if let Some(failure) = &account.usage().failure {
            footer.push(
                design::caption(format!("Last check failed: {failure}"))
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                    .into(),
            );
            // A failed check is retried by itself, backing off; this is for
            // the reader who has fixed what failed and wants it now.
            if !checking {
                footer.push(retry_failed_check(account, now).compact().outdent().into());
            } else if account.usage().snapshot.is_none() {
                // With no figures there is no "Updated" line to say so.
                footer.push(design::caption("Checking again…").into());
            }
        }
        if !footer.is_empty() {
            rows.push(design::horizontal_rule());
            rows.push(
                widget::column::with_children(footer)
                    .spacing(space::XXS)
                    .into(),
            );
        }
        widget::column::with_children(rows)
            .spacing(spacing)
            .width(Length::Fill)
            .into()
    }

    pub(super) fn account_details_origin(&self, account: &AccountState) -> Option<String> {
        if account.account.is_linked() {
            return Some(match account.account.resolved_home() {
                Some(home) => {
                    let abbreviated = crate::ui_controls::display_path(&home);
                    format!(
                        "Linked folder: {}",
                        self.account_ui.display_home_path(&abbreviated)
                    )
                }
                None => "Linked folder".to_owned(),
            });
        }
        if account.account.is_brokered() {
            return Some(format!(
                "Kept by {}",
                probe::cli_name(account.account.provider)
            ));
        }
        if account.account.is_system()
            && (account.email(&self.account_ui.registry).is_some()
                || self.account_ui.registry.label(&account.account).is_some())
        {
            return Some(format!(
                "{}'s own login",
                probe::cli_name(account.account.provider)
            ));
        }
        None
    }

    fn bar_choices_section<'a>(
        &'a self,
        account: &'a AccountState,
        snapshot: &'a UsageSnapshot,
    ) -> Option<Element<'a, Message>> {
        let windows = snapshot.ordered_windows();
        if windows.is_empty() && snapshot.credits.is_none() {
            return None;
        }
        let provider = account.account.provider;
        let selected = self.settings.usage_preview_rows.get(provider.executable());
        let default_key = selected
            .is_none()
            .then(|| default_preview_row(provider, snapshot, self.account_ui.now_ms))
            .flatten();
        let is_included = |key: &str| match selected {
            Some(_) => preview_row_included(selected, key),
            None => default_key.as_deref() == Some(key),
        };
        let mut chosen_labels: Vec<String> = windows
            .iter()
            .filter(|window| is_included(&preview_window_key(provider, window)))
            .map(|window| account::summary_label(window).to_owned())
            .collect();
        if snapshot.credits.is_some() && is_included("credits") {
            chosen_labels.push("Extra usage".to_owned());
        }
        let summary = match chosen_labels.as_slice() {
            [] if selected.is_some_and(|rows| !rows.is_empty()) => {
                format!("{} shown", selected.map_or(0, Vec::len))
            }
            [] => "Only when low".to_owned(),
            [only] => only.clone(),
            many => format!("{} shown", many.len()),
        };
        let open = self.account_ui.popover_bar_choices;
        let toggle = widget::button::custom(
            widget::row::with_children(vec![
                widget::icon(
                    if open {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    }
                    .handle(),
                )
                .size(design::COMPACT_ICON_SIZE)
                .into(),
                design::caption("Status bar")
                    .class(cosmic::theme::Text::Default)
                    .width(Length::Fill)
                    .into(),
                design::caption(summary.clone()).into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center),
        )
        .name(if open {
            "Hide status bar limit choices"
        } else {
            "Choose which limits show in the status bar"
        })
        .description(summary)
        .class(crate::ui_controls::control_style(false, None))
        .padding([space::XXS, 0.0])
        .width(Length::Fill)
        .on_press(Message::AccountUi(Action::ToggleBarChoices));
        if !open {
            return Some(toggle.into());
        }
        let mut items: Vec<Element<'a, Message>> = vec![
            toggle.into(),
            design::caption(format!(
                "Pin {} limits to the status bar. With none checked, the bar shows the week only when it runs low.",
                account.name()
            ))
            .wrapping(cosmic::iced::widget::text::Wrapping::Word)
            .into(),
        ];
        for window in windows {
            let key = preview_window_key(provider, window);
            let included = is_included(&key);
            let label = account::display_window_label(window);
            items.push(self.preview_row_toggle(account, key, included, &label));
        }
        if snapshot.credits.is_some() {
            items.push(self.preview_row_toggle(
                account,
                "credits".into(),
                is_included("credits"),
                "Extra usage",
            ));
        }
        Some(
            widget::column::with_children(items)
                .spacing(space::XS)
                .width(Length::Fill)
                .into(),
        )
    }

    pub(super) fn preview_row_toggle<'a>(
        &self,
        account: &AccountState,
        key: String,
        included: bool,
        label: &str,
    ) -> Element<'a, Message> {
        let id = account.id.clone();
        crate::ui_controls::field::checkbox(included)
            .label(label.to_owned())
            .width(Length::Fill)
            .on_toggle(move |included| {
                Message::AccountUi(Action::PreviewRow {
                    id: id.clone(),
                    key: key.clone(),
                    included,
                })
            })
            .tip(format!("Show {label} in the status bar"))
    }

    pub(super) fn account_header<'a>(
        &'a self,
        account: &'a AccountState,
        placement: Placement,
    ) -> Element<'a, Message> {
        let state = &self.account_ui;
        let mut title: Vec<Element<'a, Message>> = vec![design::heading(account.name()).into()];
        let several = state
            .of(account.account.provider)
            .filter(|other| other.usage().present)
            .count()
            > 1;
        // The header is where the card names its login: by the name the
        // reader gave it, else its address or short name without repeating the
        // provider heading above it. A lone system account with neither is
        // just the provider.
        if several
            || !account.account.is_system()
            || account.email(&state.registry).is_some()
            || state.registry.label(&account.account).is_some()
        {
            title.push(crate::ui_controls::FadeText::caption(state.short_name(account)).into());
        }
        let mut identity: Vec<Element<'a, Message>> = vec![
            widget::icon(crate::ui_controls::provider_icon(account.account.provider))
                .size(design::ROW_ICON_SIZE)
                .into(),
            widget::column::with_children(title)
                .width(Length::Fill)
                .into(),
        ];
        if let Some(plan) = account.plan() {
            let tip = account.plan_tooltip().expect("plan is present");
            identity.push(crate::interaction::tooltip(
                crate::ui_controls::labelled(
                    crate::ui_controls::badge(plan, design::Tone::Themed(design::accent_color)),
                    tip.plain(),
                ),
                tip,
            ));
        }
        // Reserve the trailing actions before measuring any identity metadata.
        let mut items: Vec<Element<'a, Message>> = vec![
            widget::row::with_children(identity)
                .width(Length::Fill)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        ];
        if placement == Placement::Popover {
            items.push(
                crate::ui_controls::icon_button(Icon::PopOut, "Open in the Accounts pane")
                    .compact()
                    .on_press(Message::AccountUi(Action::OpenPane))
                    .into(),
            );
        }
        widget::row::with_children(items)
            .width(Length::Fill)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into()
    }

    /// The Accounts pane: every account, as a table grouped by provider.
    pub(in crate::app) fn accounts_pane(&self) -> Element<'_, Message> {
        table::view(self)
    }
}
