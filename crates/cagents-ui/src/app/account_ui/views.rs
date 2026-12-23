//! Status bar chips, account popover, switcher, details, and Accounts pane views.

use super::*;

impl Cagents {
    pub(in crate::app) fn status_bar(&self) -> Option<Element<'_, Message>> {
        if !self.settings.show_status_bar {
            return None;
        }
        let now = self.account_ui.now_ms;
        let compact = self.window_geometry.width < COMPACT_WIDTH;
        // In a narrow window the figures make way for an answer.
        let chips: Vec<Element<'_, Message>> = if self.answer_takes_figures() {
            Vec::new()
        } else {
            Account::REPORTED
                .into_iter()
                .filter_map(|provider| self.provider_chip(provider, now, compact))
                .collect()
        };
        let bar = widget::container(
            widget::row::with_children(vec![
                widget::row::with_children(chips)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .into(),
                self.notice_row(),
                widget::row::with_children(vec![
                    // Read-only, beside the device chooser it describes.
                    self.device_load_status(compact),
                    widget::container(design::vertical_rule())
                        .height(12)
                        .padding(Padding::from([0.0, space::XXS]))
                        .into(),
                    self.phone_status_control(),
                    self.device_status_control(),
                ])
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .height(STATUS_BAR_HEIGHT - design::BORDER_WIDTH)
        // The rule above runs to the window edge; the trailing control stays
        // out of the resize border.
        .padding(Padding {
            right: space::S + self.trailing_edge_inset(),
            ..Padding::from([0.0, space::S])
        })
        .align_y(Alignment::Center);
        Some(
            widget::column::with_children(vec![design::horizontal_rule(), bar.into()])
                .width(Length::Fill)
                .into(),
        )
    }

    /// The account a provider's chip reports, and how many more the popover
    /// lists: the one new conversations use. That is the default, or while
    /// it cannot take work, the signed-in plan new work goes to. An account
    /// that is only still being checked leads as itself; failing that, the
    /// first listed.
    pub(super) fn chip_lead(&self, provider: Provider) -> Option<(&AccountState, usize)> {
        let state = &self.account_ui;
        if !state.uses(provider) {
            return None;
        }
        let present: Vec<&AccountState> = state
            .of(provider)
            .filter(|account| state.shown_in_switcher(account))
            .collect();
        let used = self.default_account(provider).id();
        let lead = present
            .iter()
            .find(|account| account.id == used)
            .or_else(|| {
                present
                    .iter()
                    .find(|account| state.registry.is_default(&account.account))
            })
            .or_else(|| present.first())
            .copied()?;
        Some((lead, present.len() - 1))
    }

    /// A provider's chip: [`Self::chip_lead`]'s figures, for the rows the
    /// reader chose to preview.
    pub(super) fn provider_chip(
        &self,
        provider: Provider,
        now: Millis,
        compact: bool,
    ) -> Option<Element<'_, Message>> {
        let mode = self.settings.account_usage_display;
        let state = &self.account_ui;
        let (lead, others) = self.chip_lead(provider)?;
        let name = if others > 0 {
            format!("{} ({})", lead.name(), state.display_name(lead))
        } else {
            lead.name().to_owned()
        };
        let selected = self.settings.usage_preview_rows.get(provider.executable());
        let mut previews = preview_chips(lead, &name, now, selected, mode);
        // Only a deliberately empty selection leaves no preview: the chip is
        // then just the provider.
        let mut summary = previews.first().cloned().unwrap_or_else(|| Chip {
            text: lead.name().to_owned(),
            usage_fraction: None,
            tone: ChipTone::Current,
            essential: true,
            tooltip: RichTip::new(format!("{name} usage · no preview rows selected")),
        });
        if previews.len() > 1 {
            summary.tooltip = previews.iter().skip(1).fold(summary.tooltip, |tip, chip| {
                tip.append(chip.tooltip.clone())
            });
        }
        if previews.is_empty() {
            previews.push(summary.clone());
        }
        if others > 0 {
            summary.tooltip = summary.tooltip.note(format!(
                "{others} more {} account{}",
                lead.name(),
                if others == 1 { "" } else { "s" }
            ));
        }
        let popover_account = self
            .account_popover()
            .filter(|account| account.account.provider == provider);
        let open = popover_account.is_some() && !self.modal_is_open();
        let mut items: Vec<Element<'_, Message>> = vec![
            widget::icon(crate::ui_controls::provider_icon(provider))
                .size(CHIP_ICON_SIZE)
                .into(),
        ];
        for preview in previews {
            if let Some(fraction) = preview.usage_fraction {
                items.push(crate::interaction::tooltip(
                    crate::ui_controls::budget_radial_toned(fraction, preview.tone.ring_tone()),
                    preview.tooltip.clone(),
                ));
            }
            if !compact || preview.essential {
                items.push(
                    design::caption(preview.text)
                        .wrapping(cosmic::iced::widget::text::Wrapping::None)
                        .class(preview.tone.text_class())
                        .into(),
                );
            }
        }
        if others > 0 && !compact {
            items.push(
                design::caption(format!("+{others}"))
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        let button = widget::button::custom(
            widget::row::with_children(items)
                .spacing(design::GRID_UNIT * 1.5)
                .align_y(Alignment::Center),
        )
        .name(summary.tooltip.plain())
        .id(chip_id(provider))
        .selected(open)
        .class(crate::ui_controls::control_style(open, None))
        .height(CHIP_HEIGHT)
        .padding(Padding::from([0.0, design::GRID_UNIT * 1.5]))
        .on_press(Message::AccountUi(Action::Popover(Some(
            popover_account.map_or_else(|| lead.id.clone(), |account| account.id.clone()),
        ))));
        let anchor = crate::interaction::tooltip(button, summary.tooltip);
        Some(self.chrome_popover(chrome_ui::Popup::Account(provider), anchor, open))
    }

    /// What provider `provider`'s open popover shows: the account it is on,
    /// and the provider's others to switch to. `None` while it isn't open.
    pub(in crate::app) fn account_popover_content(
        &self,
        provider: Provider,
    ) -> Option<Element<'_, Message>> {
        let shown = self
            .account_popover()
            .filter(|account| account.account.provider == provider)?;
        let now = self.account_ui.now_ms;
        let (_, others) = self.chip_lead(provider)?;
        // The details start where the switcher's rows start their content,
        // inside the rows' highlight, so the provider's glyph and the
        // account's name stand on the rows' gauge and name columns.
        let mut sections = vec![
            widget::container(self.account_details(shown, now, Placement::Popover))
                .padding([0.0, design::list::INSET])
                .into(),
        ];
        if others > 0 {
            sections.push(design::horizontal_rule());
            sections.push(self.account_switcher(provider, &shown.id, now));
        }
        Some(self.account_popover_body(provider, sections))
    }

    pub(super) fn account_popover_body<'a>(
        &self,
        provider: Provider,
        sections: Vec<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        // Reserve the status bar and a small separation from the window edge.
        // The complete surface scrolls, so warnings and every account remain
        // reachable even when their labels span several lines.
        let height = (self.window_geometry.height - CHIP_HEIGHT - 2.0 * space::XS).max(0.0);
        widget::container(crate::ui_controls::popover_scroll(
            widget::column::with_children(sections).spacing(space::S),
            widget::Id::new(format!("account-popover-{}", provider.executable())),
            height,
            crate::ui_controls::SCROLLING_FRAME,
        ))
        .width(account_popover_width())
        .into()
    }

    /// The popover's list of every account of a provider and its usage figure,
    /// to select a Cagents-managed default or inspect an Omp login.
    pub(super) fn account_switcher<'a>(
        &'a self,
        provider: Provider,
        shown: &AccountId,
        now: Millis,
    ) -> Element<'a, Message> {
        let mode = self.settings.account_usage_display;
        let state = &self.account_ui;
        // The account the pane names as having the most to spare, so the
        // two agree.
        let next_up = self.most_to_spare(provider);
        let starts = self.starts_new_work(provider);
        let rows: Vec<Element<'a, Message>> = state
            .of(provider)
            .filter(|account| state.shown_in_switcher(account))
            .map(|account| {
                let selected = &account.id == shown;
                let chosen_automatically = selected
                    && starts
                        .as_ref()
                        .is_some_and(|starts| starts.chose(&account.id));
                let conflict = state.login_conflict(account);
                let mut items: Vec<Element<'a, Message>> = Vec::new();
                let summary = choice_chip(account, now, mode);
                match conflict
                    .is_none()
                    .then_some(summary.usage_fraction)
                    .flatten()
                {
                    Some(fraction) => items.push(crate::ui_controls::budget_radial_toned(
                        fraction,
                        summary.tone.ring_tone(),
                    )),
                    None => items.push(
                        iced::widget::Space::new()
                            .width(design::RADIAL_GAUGE_SIZE)
                            .height(design::RADIAL_GAUGE_SIZE)
                            .into(),
                    ),
                }
                // The login has the row's whole width, and its origin and
                // usage share the line under it: an address has no spaces
                // to wrap at, so beside the usage it ran under it. A long
                // login gives way in the middle, keeping the domain that
                // often tells two addresses apart.
                let (usage, tone) = match &conflict {
                    Some(conflict) => (conflict.label().to_owned(), summary.tone),
                    // Figures for a home that has gone are stale; the state
                    // takes the usage's place rather than fading off the
                    // origin beside it.
                    None if !account.usage().present => ("Unavailable".to_owned(), ChipTone::Stale),
                    None => (summary.text, summary.tone),
                };
                let name: Element<'a, Message> =
                    crate::ui_controls::fade_text(state.display_name(account).to_owned())
                        .edge(crate::ui_controls::FadeEdge::Middle)
                        .width(Length::Fill)
                        .into();
                // Which account new work starts on, and which has the most
                // to spare, each named the same as in the pane, so the two
                // are not mistaken for one another. The popover opens on the
                // account new work starts on, and choosing a row makes it the
                // default, so a checked row says only how it was chosen; the
                // full tag is for a row the check is not on, as while a
                // provider's or a conflicting login is inspected, or the
                // default is out and another stands in for it.
                let mut tags = Vec::new();
                if let Some((label, why)) = starts.as_ref().and_then(|starts| {
                    if selected {
                        starts.checked_tag(&account.id)
                    } else {
                        starts.tag(&account.id)
                    }
                }) {
                    tags.push(crate::interaction::tooltip(
                        design::caption(label).wrapping(cosmic::iced::widget::text::Wrapping::None),
                        why,
                    ));
                }
                if let Some(next) = next_up.filter(|next| next.account == account.id) {
                    // Why, as the pane's caption says it, so the tag does
                    // not sit unexplained above a forecast that runs the
                    // account out.
                    tags.push(crate::interaction::tooltip(
                        design::caption("Most to spare")
                            .wrapping(cosmic::iced::widget::text::Wrapping::None),
                        next.caption(state.forecasts.accounts.get(&account.id)),
                    ));
                }
                let name = if tags.is_empty() {
                    name
                } else {
                    widget::row::with_children(
                        std::iter::once(name).chain(tags).collect::<Vec<_>>(),
                    )
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into()
                };
                items.push(
                    widget::column::with_children(vec![
                        name,
                        widget::row::with_children(vec![
                            crate::ui_controls::FadeText::caption({
                                // An account named for where it lives is not
                                // told so twice.
                                state
                                    .account_origin(account)
                                    .filter(|origin| *origin != state.display_name(account))
                                    .map(Cow::into_owned)
                                    .unwrap_or_default()
                            })
                            .width(Length::Fill)
                            .into(),
                            design::caption(usage)
                                .class(tone.text_class())
                                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                                .into(),
                        ])
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .into(),
                    ])
                    .width(Length::Fill)
                    .into(),
                );
                // The account shown is checked; the fill is where the
                // keyboard and the pointer are.
                items.push(crate::ui_controls::choice_mark(selected));
                widget::button::custom(
                    widget::row::with_children(items)
                        .spacing(space::S)
                        .align_y(Alignment::Center),
                )
                .name(if account.account.is_brokered() || conflict.is_some() {
                    format!("View {} usage", state.display_name(account))
                } else if chosen_automatically {
                    // Checked because cagents chose it, not because it is
                    // the default.
                    format!("{}, chosen automatically", state.display_name(account))
                } else {
                    format!("Use {} by default", state.display_name(account))
                })
                .description(
                    if chosen_automatically && conflict.is_none() && !account.account.is_brokered()
                    {
                        "Press to use it by default"
                    } else {
                        ""
                    },
                )
                .selected(selected)
                .class(crate::sidebar::menu_row_style())
                .padding([space::XS, space::S])
                .width(Length::Fill)
                .on_press(Message::AccountUi(Action::ShowAccount(account.id.clone())))
                .into()
            })
            .collect();
        crate::ui_controls::pointer_moves_focus(
            widget::column::with_children(rows)
                .spacing(space::XXS)
                .width(Length::Fill),
        )
    }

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
                    rows.extend(snapshot.windows.iter().map(|window| {
                        let provider = account.account.provider;
                        let key = preview_window_key(provider, window);
                        let included = preview_row_included(
                            provider,
                            snapshot,
                            now,
                            self.settings
                                .usage_preview_rows
                                .get(account.account.provider.executable()),
                            &key,
                        );
                        let toggle = self.preview_row_toggle(account, key, included, &window.label);
                        usage_window_row(
                            window,
                            now,
                            account.usage_tone(window, now),
                            toggle,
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
                                self.preview_row_toggle(
                                    account,
                                    "credits".into(),
                                    preview_row_included(
                                        account.account.provider,
                                        snapshot,
                                        now,
                                        self.settings
                                            .usage_preview_rows
                                            .get(account.account.provider.executable()),
                                        "credits",
                                    ),
                                    "Extra usage",
                                ),
                                design::caption(credits.summary())
                                    .class(cosmic::theme::Text::Default)
                                    .into(),
                            ])
                            .into(),
                        );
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
                UsageSource::Live => " · from a running conversation",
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
                footer.push(retry_failed_check(account, now));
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
        // reader gave it, else its address. A lone system account with
        // neither is just the provider.
        if several
            || !account.account.is_system()
            || account.email(&state.registry).is_some()
            || state.registry.label(&account.account).is_some()
        {
            title.push(crate::ui_controls::FadeText::caption(state.display_name(account)).into());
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
