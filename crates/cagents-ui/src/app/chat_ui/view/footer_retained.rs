//! Retained subtree for the chat composer's footer status bar (`chat-footer`).
//!
//! When no footer picker is open (`account_picker`, `model_picker`,
//! `permission_picker`) and no scheduled runs are active on the chat, the
//! entire footer builds through a pure function pointer
//! `fn(&ChatFooterProps) -> Element<'static, Message>` inside
//! [`cagents_ui_kit::retained_subtree::RetainedSubtree::pure`]. Unchanged
//! frames (including idle frames, typing in the draft, streaming prose without
//! usage changes, and unrelated updates in other panes) skip building,
//! diffing, named-state sweeping, and shaping/laying out every footer control
//! across all visible chat panes. Opening a picker or showing schedule
//! controls switches to
//! [`cagents_ui_kit::retained_subtree::RetainedSubtree::live`] with the same
//! `ChatFooterProps` type parameter so tree identity and focus never reset.

use super::*;

#[cfg(test)]
thread_local! {
    /// How many times a retained chat footer rebuilt.
    static CHAT_FOOTER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(in crate::app::chat_ui) fn chat_footer_builds() -> usize {
    CHAT_FOOTER_BUILDS.with(std::cell::Cell::get)
}

#[derive(Clone, PartialEq, Eq)]
enum FooterAccountGlyph {
    Radial {
        fraction_bits: u32,
        tone: crate::app::account_ui::ChipTone,
    },
    UnknownRadial,
    Avatar {
        passive: bool,
    },
}

#[derive(Clone, PartialEq)]
struct FooterAccountProps {
    interactive: bool,
    glyph: FooterAccountGlyph,
    current: String,
    shorter_warning: Option<(String, crate::app::account_ui::ChipTone)>,
    accessible_name: String,
    tip: crate::interaction::RichTip<'static>,
}

#[derive(Clone, PartialEq, Eq)]
struct FooterAllowEditsProps {
    enabled: bool,
    tip: String,
}

#[derive(Clone, PartialEq)]
struct FooterModelProps {
    provider: Provider,
    transitioning: bool,
    drawn: String,
    full_label: String,
    accessible_name: String,
    tip: crate::interaction::RichTip<'static>,
}

#[derive(Clone, PartialEq)]
struct FooterPermissionsProps {
    transitioning: bool,
    must_choose: bool,
    label: String,
    accessible_name: String,
    tip: crate::interaction::RichTip<'static>,
}

#[derive(Clone, PartialEq, Eq)]
struct FooterSpendProps {
    meter: Option<(u32, String, String)>,
    cost: Option<(String, String)>,
}

#[derive(Clone, PartialEq)]
pub(super) struct ChatFooterProps {
    theme_hash: u64,
    typography_epoch: u64,
    target: Target,
    picker_opener: Option<widget::Id>,
    fit: FooterFit,
    status_bar: crate::settings::ComposerStatusBar,
    works_in: Option<(String, bool)>,
    branch: Option<String>,
    connecting: Option<Option<String>>,
    account: Option<FooterAccountProps>,
    allow_edits: Option<FooterAllowEditsProps>,
    model: Option<FooterModelProps>,
    permissions: Option<FooterPermissionsProps>,
    notice: Option<permissions::Notice>,
    spend: Option<FooterSpendProps>,
}

fn footer_picker_close(
    target: Target,
    opener: Option<widget::Id>,
    control: &str,
    outside: Action,
) -> crate::ui_controls::Close<Message> {
    crate::ui_controls::Close::new(
        Message::ChatUi(outside),
        opener.unwrap_or_else(|| card_control_id(target.card, control)),
        move |opener| Message::ChatUi(Action::DismissPicker(target, opener)),
    )
}

fn build_chat_footer(props: &ChatFooterProps) -> Element<'static, Message> {
    #[cfg(test)]
    CHAT_FOOTER_BUILDS.with(|builds| builds.set(builds.get() + 1));

    let target = props.target;
    let fit = props.fit;
    let status_bar = props.status_bar;

    let mut status: Vec<Element<'static, Message>> = Vec::new();
    if let Some((works_in, fitted)) = &props.works_in {
        let shown = match works_in.strip_prefix("Works in ") {
            Some(place) if fit == FooterFit::Tight => place,
            _ => works_in.as_str(),
        };
        let label = crate::ui_controls::FadeText::caption(shown.to_owned()).limit(FOOTER_LABEL);
        let label: Element<'static, Message> = if fit == FooterFit::Tight {
            crate::ui_controls::labelled(label, works_in.clone())
        } else {
            label.into()
        };
        status.push(crate::interaction::tooltip_above(
            footer_cell(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(Icon::Folder.handle(), 12),
                    label,
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
            ),
            if *fitted {
                works_in.clone()
            } else {
                format!("{works_in}\nOnly shown here; its files and branch stay where it works")
            },
        ));
    } else if let Some(branch) = &props.branch {
        let label = crate::ui_controls::FadeText::caption(branch.clone()).limit(fit.label_limit());
        let label = if fit == FooterFit::Narrow {
            label.least(FOOTER_NAME_LEAST)
        } else {
            label
        };
        let cell = footer_cell(
            widget::row::with_children(vec![
                crate::ui_controls::passive_icon(crate::sidebar::worktree_icon(), 12),
                label.into(),
            ])
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        );
        status.push(if fit == FooterFit::Wide {
            bounded(cell, branch, "Branch", fit.label_limit())
        } else {
            crate::interaction::tooltip_above(cell, format!("Branch: {branch}"))
        });
    }

    let mut account_control = props.account.as_ref().map(|account| {
        let named = fit != FooterFit::Tight;
        let glyph: Element<'static, Message> = match account.glyph {
            FooterAccountGlyph::Radial {
                fraction_bits,
                tone,
            } => crate::ui_controls::budget_radial_toned(
                f32::from_bits(fraction_bits),
                tone.ring_tone(),
            ),
            FooterAccountGlyph::UnknownRadial => crate::ui_controls::unknown_radial(),
            FooterAccountGlyph::Avatar { passive: true } => {
                crate::ui_controls::passive_icon(Icon::Avatar.handle(), design::COMPACT_ICON_SIZE)
            }
            FooterAccountGlyph::Avatar { passive: false } => widget::icon(Icon::Avatar.handle())
                .size(design::COMPACT_ICON_SIZE)
                .into(),
        };
        let make_label = || -> Element<'static, Message> {
            let name = crate::ui_controls::FadeText::caption(account.current.clone());
            if fit == FooterFit::Wide {
                name.into()
            } else {
                name.limit(fit.label_limit())
                    .least(FOOTER_NAME_LEAST)
                    .into()
            }
        };
        let make_shorter = || -> Option<Element<'static, Message>> {
            let (words, tone) = account.shorter_warning.as_ref()?;
            let text =
                crate::ui_controls::FadeText::caption(words.clone()).class(tone.text_class());
            Some(if fit == FooterFit::Wide {
                text.into()
            } else {
                text.limit(fit.label_limit())
                    .least(FOOTER_NAME_LEAST)
                    .into()
            })
        };
        if !account.interactive {
            return crate::interaction::tooltip_above(
                footer_cell(crate::ui_controls::labelled(
                    widget::row::with_children(
                        std::iter::once(glyph)
                            .chain(named.then(make_label))
                            .chain(make_shorter()),
                    )
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                    account.accessible_name.clone(),
                )),
                account.tip.clone(),
            );
        }
        let chevron: Element<'static, Message> = widget::icon(Icon::ChevronDown.handle())
            .size(design::COMPACT_ICON_SIZE)
            .into();
        let anchor = widget::button::custom(
            widget::row::with_children([
                glyph,
                if named {
                    let body: Element<'static, Message> = match make_shorter() {
                        Some(warning) => widget::row::with_children([make_label(), warning])
                            .spacing(step::GAP_XS)
                            .align_y(Alignment::Center)
                            .into(),
                        None => make_label(),
                    };
                    crate::ui_controls::trailing(body, chevron, step::GAP_XS)
                } else {
                    chevron
                },
            ])
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name(account.accessible_name.clone())
        .id(card_control_id(
            target.card,
            super::super::ACCOUNT_PICKER_CONTROL,
        ))
        .class(crate::ui_controls::control_style(false, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::AccountPicker(target, true)));
        let anchor = crate::interaction::menu_tooltip_above(anchor, account.tip.clone(), false);
        crate::ui_controls::popover(
            anchor,
            None,
            widget::popover::Position::Top,
            footer_picker_close(
                target,
                props.picker_opener.clone(),
                super::super::ACCOUNT_PICKER_CONTROL,
                Action::AccountPicker(target, false),
            ),
        )
    });

    if fit != FooterFit::Tight {
        status.extend(account_control.take());
    }

    if let Some(words) = &props.connecting {
        status.push(footer_cell(
            widget::container(words.as_ref().map_or_else(
                || widget::Space::new().into(),
                |words| -> Element<'static, Message> {
                    crate::ui_controls::FadeText::caption(words.clone()).into()
                },
            ))
            .height(design::line_caption()),
        ));
    }

    let allow_edits: Option<Element<'static, Message>> = props.allow_edits.as_ref().map(|edits| {
        let button = widget::button::custom(
            design::caption("Allow edits").wrapping(iced::widget::text::Wrapping::None),
        )
        .name("Allow edits")
        .description(edits.tip.clone())
        .id(card_control_id(target.card, ALLOW_EDITS_CONTROL))
        .class(crate::ui_controls::control_style(false, None))
        .padding(CONTROL_PADDING)
        .on_press_maybe(edits.enabled.then(|| action(Action::AllowEdits(target))));
        crate::interaction::tooltip_above(button, edits.tip.clone())
    });

    let model: Option<Element<'static, Message>> = props.model.as_ref().map(|model| {
        let limit = fit.label_limit();
        if model.transitioning {
            if fit == FooterFit::Tight {
                crate::interaction::tooltip_above(
                    footer_cell(
                        crate::ui_controls::FadeText::caption(model.drawn.clone())
                            .limit(limit)
                            .least(FOOTER_NAME_LEAST),
                    ),
                    format!("Model: {}", model.full_label),
                )
            } else {
                let cell = footer_cell(
                    crate::ui_controls::FadeText::caption(model.full_label.clone()).limit(limit),
                );
                bounded(cell, &model.full_label, "Model", limit)
            }
        } else {
            let anchor = widget::button::custom(
                widget::row::with_children([
                    widget::icon(crate::ui_controls::provider_icon(model.provider))
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                    crate::ui_controls::trailing(
                        crate::ui_controls::FadeText::caption(model.drawn.clone())
                            .limit(limit)
                            .least(FOOTER_NAME_LEAST),
                        widget::icon(Icon::ChevronDown.handle()).size(design::COMPACT_ICON_SIZE),
                        step::GAP_XS,
                    ),
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
            )
            .name(model.accessible_name.clone())
            .id(card_control_id(
                target.card,
                super::super::MODEL_PICKER_CONTROL,
            ))
            .class(crate::ui_controls::control_style(false, None))
            .padding(CONTROL_PADDING)
            .on_press(action(Action::ModelPicker(target, true)));
            let anchor = crate::interaction::menu_tooltip_above(anchor, model.tip.clone(), false);
            crate::ui_controls::popover(
                anchor,
                None,
                widget::popover::Position::Top,
                footer_picker_close(
                    target,
                    props.picker_opener.clone(),
                    super::super::MODEL_PICKER_CONTROL,
                    Action::ModelPicker(target, false),
                ),
            )
        }
    });

    let permissions_btn: Option<Element<'static, Message>> =
        props.permissions.as_ref().map(|permissions| {
            if permissions.transitioning {
                footer_cell(crate::ui_controls::FadeText::caption(
                    permissions.label.clone(),
                ))
            } else {
                let anchor = widget::button::custom(crate::ui_controls::trailing(
                    if permissions.must_choose {
                        crate::ui_controls::FadeText::caption(permissions.label.clone())
                            .class(cosmic::theme::Text::Custom(design::warning_text))
                    } else {
                        crate::ui_controls::FadeText::caption(permissions.label.clone())
                    },
                    widget::icon(Icon::ChevronDown.handle()).size(design::COMPACT_ICON_SIZE),
                    step::GAP_XS,
                ))
                .name(permissions.accessible_name.clone())
                .id(card_control_id(
                    target.card,
                    super::super::PERMISSION_PICKER_CONTROL,
                ))
                .class(crate::ui_controls::control_style(false, None))
                .padding(CONTROL_PADDING)
                .on_press(action(Action::PermissionPicker(target, true)));
                crate::interaction::menu_tooltip_above(anchor, permissions.tip.clone(), false)
            }
        });

    let notice_btn: Option<Element<'static, Message>> = props.notice.as_ref().map(|notice| {
        let tip = if fit == FooterFit::Wide {
            crate::interaction::TipBody::from("Resolve blocked permissions")
        } else {
            crate::interaction::RichTip::new("Resolve blocked permissions")
                .note(notice.to_string())
                .into()
        };
        let control = widget::button::custom(
            widget::row::with_children(
                std::iter::once(crate::ui_controls::passive_icon(
                    Icon::Warning,
                    design::COMPACT_ICON_SIZE,
                ))
                .chain((fit == FooterFit::Wide).then(|| {
                    let warning = cosmic::theme::Text::Custom(design::warning_text);
                    match notice {
                        permissions::Notice::One(tool) => crate::ui_controls::trailing(
                            crate::ui_controls::FadeText::caption(tool.clone())
                                .limit(permissions::Notice::TOOL_CHARS)
                                .class(warning),
                            design::caption("blocked")
                                .class(warning)
                                .wrapping(iced::widget::text::Wrapping::None),
                            space::XS,
                        ),
                        many @ permissions::Notice::Many(_) => design::caption(many.to_string())
                            .class(warning)
                            .wrapping(iced::widget::text::Wrapping::None)
                            .into(),
                    }
                })),
            )
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name("Resolve blocked permissions")
        .id(card_control_id(
            target.card,
            super::super::PERMISSION_RESOLVE_CONTROL,
        ))
        .class(crate::ui_controls::control_style(false, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::ResolvePermissions(target)));
        crate::interaction::tooltip_above(control, tip)
    });

    let spend: Option<Element<'static, Message>> = props.spend.as_ref().map(|spend_props| {
        let mut spend_items: Vec<Element<'static, Message>> = Vec::with_capacity(2);
        if let Some((fraction_bits, figure, detail)) = &spend_props.meter {
            let ring = crate::ui_controls::labelled(
                crate::ui_controls::budget_radial(f32::from_bits(*fraction_bits)),
                detail.clone(),
            );
            spend_items.push(crate::interaction::tooltip_above(
                widget::row::with_children(std::iter::once(ring).chain(
                    (fit != FooterFit::Tight).then(|| {
                        design::caption(figure.clone())
                            .wrapping(iced::widget::text::Wrapping::None)
                            .into()
                    }),
                ))
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
                detail.clone(),
            ));
        }
        if let Some((label, tooltip)) = &spend_props.cost {
            let caption =
                design::caption(label.clone()).wrapping(iced::widget::text::Wrapping::None);
            spend_items.push(if label == tooltip {
                caption.into()
            } else {
                crate::interaction::tooltip_above(caption, tooltip.clone())
            });
        }
        footer_cell(
            widget::row::with_children(spend_items)
                .spacing(step::GAP_S)
                .align_y(Alignment::Center),
        )
    });

    let permissions_close = |toggles: &[&str]| {
        footer_picker_close(
            target,
            props.picker_opener.clone(),
            super::super::PERMISSION_PICKER_CONTROL,
            Action::PermissionPicker(target, false),
        )
        .placed_by_anchor(
            toggles
                .iter()
                .map(|control| card_control_id(target.card, control)),
        )
    };
    let (permissions_control, notice, anchor_on_footer) = match (permissions_btn, notice_btn) {
        (Some(trigger), None) => (
            Some(crate::ui_controls::scrolling_popover(
                trigger,
                None,
                widget::popover::Position::Top,
                permissions_close(&[super::super::PERMISSION_PICKER_CONTROL]),
            )),
            None,
            false,
        ),
        (None, Some(resolve)) => (
            None,
            Some(crate::ui_controls::scrolling_popover(
                resolve,
                None,
                widget::popover::Position::Top,
                permissions_close(&[super::super::PERMISSION_RESOLVE_CONTROL]),
            )),
            false,
        ),
        (permissions_control, notice) => (permissions_control, notice, true),
    };

    let actions: Vec<Element<'static, Message>> =
        account_control.into_iter().chain(notice).collect();
    let trailing: Element<'static, Message> = if fit == FooterFit::Tight {
        let beside = |lead: Option<Element<'static, Message>>,
                      trail: Option<Element<'static, Message>>,
                      keep: f32|
         -> Option<Element<'static, Message>> {
            match (lead, trail) {
                (Some(lead), Some(trail)) => Some(crate::ui_controls::trailing_keeping(
                    lead,
                    trail,
                    step::GAP_XS,
                    keep,
                )),
                (lead, trail) => lead.or(trail),
            }
        };
        let mode = beside(permissions_control, spend, TIGHT_PERMISSIONS_LEAST);
        beside(model, mode, TIGHT_MODEL_LEAST).unwrap_or_else(|| {
            widget::row::with_children(Vec::<Element<'static, Message>>::new()).into()
        })
    } else {
        widget::row::with_children(
            [allow_edits, model, permissions_control, spend]
                .into_iter()
                .flatten(),
        )
        .spacing(step::GAP_XS)
        .align_y(Alignment::Center)
        .into()
    };

    let footer_row: Element<'static, Message> = if fit == FooterFit::Wide {
        let mut leading = status;
        leading.extend(actions);
        widget::row::with_children(vec![
            widget::container(
                widget::flex_row(leading)
                    .spacing(step::GAP_XS as u16)
                    .align_items(Alignment::Center),
            )
            .width(Length::Fill)
            .into(),
            trailing,
        ])
        .spacing(step::GAP_S)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into()
    } else {
        let status = widget::row::with_children(status)
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center);
        let leading: Element<'static, Message> = if actions.is_empty() {
            status.into()
        } else {
            crate::ui_controls::trailing(
                status,
                widget::row::with_children(actions)
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                step::GAP_XS,
            )
        };
        if fit == FooterFit::Tight {
            crate::ui_controls::trailing_apart(leading, trailing, step::GAP_S, TIGHT_LEADING_LEAST)
        } else {
            widget::row::with_children(vec![
                widget::container(crate::ui_controls::shrinkable(leading))
                    .width(Length::Fill)
                    .into(),
                trailing,
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into()
        }
    };

    let footer = if anchor_on_footer {
        crate::ui_controls::scrolling_popover(
            footer_row,
            None,
            widget::popover::Position::Top,
            permissions_close(&[
                super::super::PERMISSION_PICKER_CONTROL,
                super::super::PERMISSION_RESOLVE_CONTROL,
            ]),
        )
    } else {
        footer_row
    };

    crate::interaction::context_menu_lazy(
        widget::container(footer)
            .id(card_control_id(target.card, "chat-footer"))
            .padding(iced::Padding::from([0.0, step::GAP_M + FOOTER_INSET]).bottom(step::GAP_M)),
        move || composer_status_bar_menu(status_bar),
    )
}

impl Runtime {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn retained_chat_footer(
        &self,
        theme_hash: u64,
        transitioning: bool,
        context_display: crate::settings::AccountUsageDisplay,
        status_bar: crate::settings::ComposerStatusBar,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
        place: &Place,
        connecting: Option<Option<Cow<'static, str>>>,
        accounts: Option<&ChatAccounts<'_>>,
        offers: &[Offer<'_>],
    ) -> Element<'static, Message> {
        let snapshot = &self.snapshot;
        let works_in = place
            .works_in
            .as_ref()
            .map(|works_in| (works_in.clone(), place.fitted));
        let branch = if works_in.is_none() && status_bar.branch && fit != FooterFit::Tight {
            place.branch.clone()
        } else {
            None
        };

        let mut account = None;
        let mut allow_edits = None;
        let mut model = None;
        let mut permissions_props = None;

        if !self.closed_elsewhere {
            if status_bar.account
                && let Some(accounts) = accounts
            {
                let named = fit != FooterFit::Tight;
                let gauge = accounts.gauge;
                let unread = accounts
                    .choices
                    .current_unread()
                    .filter(|_| gauge.is_none() && self.said_out_of_usage().is_none());
                let shorter_warning = if !named || self.said_out_of_usage().is_some() {
                    None
                } else {
                    gauge.and_then(|gauge| gauge.shorter_warning.clone())
                };
                let interactive = !transitioning && self.choosing() && accounts.choosable;
                let glyph = match gauge {
                    Some(gauge) => FooterAccountGlyph::Radial {
                        fraction_bits: gauge.fraction.to_bits(),
                        tone: gauge.tone,
                    },
                    None if unread.is_some() => FooterAccountGlyph::UnknownRadial,
                    None => FooterAccountGlyph::Avatar {
                        passive: !interactive,
                    },
                };
                let usage = |tip: crate::interaction::RichTip<'static>| match (gauge, unread) {
                    (Some(gauge), _) => gauge.detail(tip),
                    (_, Some(reason)) => tip.note(reason.to_owned()),
                    _ => tip,
                };
                let (accessible_name, tip) = if !interactive {
                    let words = match gauge {
                        Some(gauge) => format!("Account: {}, {}", accounts.current, gauge.label),
                        None => format!("Account: {}", accounts.current),
                    };
                    let tip = usage(crate::interaction::RichTip::new(accounts.current.to_owned()).note(
                        if self.session.launch.provider == Provider::Antigravity && !self.is_draft() {
                            "Antigravity keeps this chat on its original account. Start a new chat to use another account."
                        } else if !accounts.choosable {
                            "The only account signed in for this agent."
                        } else {
                            match accounts.held {
                                None => "If this account runs out, your next message moves to one with usage left.",
                                Some(HeldBy::Conversation) => {
                                    "Pinned to this chat. Start a new one to use another account."
                                }
                                Some(HeldBy::Project) => {
                                    "Chosen for this project, so this chat stays on it. To use another account, start a new one and pick it there."
                                }
                                Some(HeldBy::ProjectElsewhere) => {
                                    "If this account runs out, your next message moves to the one chosen for this project."
                                }
                            }
                        },
                    ));
                    (words, tip)
                } else {
                    let accessible_name = match gauge {
                        None => format!("Choose an account, now {}", accounts.current),
                        Some(gauge) => format!(
                            "Choose an account, now {}, {}",
                            accounts.current, gauge.label
                        ),
                    };
                    let tip = crate::workspace_widget::shortcut_tooltip_named(
                        crate::workspace_widget::GlobalShortcut::ChatAccount,
                        shortcuts,
                        "Choose an account",
                    );
                    let tip = if fit == FooterFit::Wide {
                        tip
                    } else {
                        tip.row(
                            crate::interaction::TipRow::new("Account", accounts.current.to_owned())
                                .named(),
                        )
                    };
                    let tip = match self.rerouted(accounts) {
                        Some(why) => tip.note(why),
                        None => tip,
                    };
                    (accessible_name, usage(tip))
                };
                account = Some(FooterAccountProps {
                    interactive,
                    glyph,
                    current: accounts.current.to_owned(),
                    shorter_warning,
                    accessible_name,
                    tip,
                });
            }

            let draft = self.is_draft();
            if status_bar.model
                && ((snapshot.capabilities.model_selection && !snapshot.models.is_empty()) || draft)
            {
                let own = offers
                    .iter()
                    .find(|offer| offer.provider == self.session.launch.provider);
                let default_effort = own
                    .and_then(|offer| offer.catalog)
                    .and_then(|catalog| catalog.default_effort(self.shown_model().id));
                let label = footer_model_label(
                    snapshot,
                    self.shown_model(),
                    draft,
                    self.session.launch.provider,
                    fit,
                    own.and_then(|offer| advertised_default(offer.models, offer.catalog)),
                    default_effort,
                );
                if transitioning {
                    let full_label = label.into_owned();
                    let drawn = if fit == FooterFit::Tight {
                        without_default(Cow::Borrowed(full_label.as_str())).into_owned()
                    } else {
                        full_label.clone()
                    };
                    model = Some(FooterModelProps {
                        provider: self.session.launch.provider,
                        transitioning: true,
                        drawn,
                        full_label,
                        accessible_name: String::new(),
                        tip: crate::interaction::RichTip::default(),
                    });
                } else {
                    let label = if self.fast_mode_on() {
                        Cow::Owned(format!("{label} · Fast"))
                    } else {
                        label
                    };
                    let tip = crate::workspace_widget::shortcut_tooltip_named(
                        crate::workspace_widget::GlobalShortcut::ChatModel,
                        shortcuts,
                        "Choose a model",
                    );
                    let tight = fit == FooterFit::Tight;
                    let limit = fit.label_limit();
                    let mut tooltip = if tight || label.chars().count() > limit {
                        tip.row(crate::interaction::TipRow::new("Model", label.to_string()).named())
                    } else {
                        tip
                    };
                    let accessible_name = format!("Choose a model, now {label}");
                    if !draft
                        && let Some(choice) = staged_model_choice(snapshot, self.chosen_model())
                    {
                        tooltip = tooltip.note(format!("{choice} applies from the next turn."));
                    }
                    let full_label = label.into_owned();
                    let drawn = if tight {
                        without_default(Cow::Borrowed(full_label.as_str())).into_owned()
                    } else {
                        full_label.clone()
                    };
                    model = Some(FooterModelProps {
                        provider: self.session.launch.provider,
                        transitioning: false,
                        drawn,
                        full_label,
                        accessible_name,
                        tip: tooltip,
                    });
                }
            }

            if status_bar.permissions && !snapshot.capabilities.permission_modes.is_empty() {
                let modes = &snapshot.capabilities.permission_modes;
                let chosen = self.chosen_permission_mode();
                let provider = self.session.launch.provider;
                let must_choose = self.must_choose_permission_mode();
                let mode = modes
                    .iter()
                    .map(String::as_str)
                    .find(|mode| Some(*mode) == chosen)
                    .or_else(|| {
                        chosen.filter(|mode| {
                            provider == Provider::Codex
                                && chat::permission_mode::is_codex_pair(mode)
                        })
                    })
                    .map(|mode| chat::permission_mode::label(provider, mode));
                let known: Option<Cow<'_, str>> = match mode {
                    Some(mode) => Some(mode.to_owned().into()),
                    None if !must_choose && self.keeps_own_permissions() => {
                        Some(chat::permission_mode::own(provider).into())
                    }
                    None => None,
                };
                let next = self.permission_mode_from_next_turn();
                let (label, accessible_name) = if must_choose {
                    (
                        known.unwrap_or(Cow::Borrowed("Choose permissions")),
                        "Choose permissions".to_owned(),
                    )
                } else if next.is_some() {
                    let label = known.unwrap_or(Cow::Borrowed("Permissions"));
                    let name = match snapshot.permission_mode.as_deref() {
                        Some(now) => {
                            let now = chat::permission_mode::label(provider, now);
                            format!("Choose permissions, now {now}, next turn {label}")
                        }
                        None => format!("Choose permissions, next turn {label}"),
                    };
                    if self.turn_keeps_mode().is_none() {
                        (label, name)
                    } else {
                        (format!("Next turn: {label}").into(), name)
                    }
                } else {
                    let name = known.as_ref().map_or_else(
                        || "Choose permissions".to_owned(),
                        |mode| format!("Choose permissions, now {mode}"),
                    );
                    let label = known.unwrap_or(Cow::Borrowed("Permissions"));
                    (label, name)
                };
                let mut tip = crate::interaction::RichTip::default();
                if !transitioning {
                    tip = crate::workspace_widget::shortcut_tooltip_named(
                        crate::workspace_widget::GlobalShortcut::ChatPermissions,
                        shortcuts,
                        "Choose permissions",
                    );
                    if let Some(keeps) = self.turn_keeps_mode() {
                        tip = tip.note(keeps);
                    }
                    if fit == FooterFit::Wide && self.offers_edits() && !self.turn_may_edit() {
                        let enabled = self.composer_available(false);
                        let edits_tip = if enabled {
                            format!(
                                "Switch this chat to {}: allow changes inside its folder",
                                chat::permission_mode::label(Provider::Codex, EDITING_MODE)
                            )
                        } else {
                            permissions::UNAVAILABLE.to_owned()
                        };
                        allow_edits = Some(FooterAllowEditsProps {
                            enabled,
                            tip: edits_tip,
                        });
                    }
                }
                permissions_props = Some(FooterPermissionsProps {
                    transitioning,
                    must_choose,
                    label: label.into_owned(),
                    accessible_name,
                    tip,
                });
            }
        }

        let usage = &snapshot.usage;
        let cost = status_bar
            .cost
            .then(|| {
                usage
                    .cost_microusd
                    .map(|cost| {
                        let cost = dollars(cost);
                        (cost.clone(), cost)
                    })
                    .or_else(|| usage.cost_estimate.map(cost_estimate_label))
            })
            .flatten();
        let mut cost_shown = false;
        let meter = if status_bar.context {
            ContextMeter::of(usage, context_display).map(|meter| {
                let mut detail = meter.detail;
                if fit == FooterFit::Tight
                    && let Some((label, _)) = &cost
                {
                    detail.push_str(" · ");
                    detail.push_str(label);
                    cost_shown = true;
                }
                (meter.fraction.to_bits(), meter.figure, detail)
            })
        } else {
            None
        };
        let shown_cost = (!cost_shown).then_some(cost).flatten();
        let spend = (meter.is_some() || shown_cost.is_some()).then_some(FooterSpendProps {
            meter,
            cost: shown_cost,
        });

        let props = ChatFooterProps {
            theme_hash,
            typography_epoch: design::typography_epoch(),
            target: self.target,
            picker_opener: self.picker_opener.clone(),
            fit,
            status_bar,
            works_in,
            branch,
            connecting: connecting.map(|words| words.map(Cow::into_owned)),
            account,
            allow_edits,
            model,
            permissions: permissions_props,
            notice: permissions::notice(snapshot),
            spend,
        };
        cagents_ui_kit::retained_subtree::RetainedSubtree::pure(props, build_chat_footer)
            .with_size(iced::Size::new(Length::Fill, Length::Shrink))
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat_ui::test_support::mounted_chat;
    use cosmic::iced::advanced::{layout, widget::Tree};

    #[test]
    fn chat_footer_retains_across_unchanged_and_typing_frames_and_invalidates_on_change() {
        let (mut app, target, _handle) = mounted_chat(&[]);
        let renderer = crate::app::tests::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(640.0, 900.0));

        let mut tree = Tree::empty();
        let mut render = |app: &Cagents| {
            let mut element = app.chat_view(target.card);
            tree.diff(element.as_widget_mut());
            let _ = element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits);
        };

        let builds0 = chat_footer_builds();
        render(&app);
        let builds1 = chat_footer_builds();
        assert_eq!(builds1, builds0 + 1, "first frame builds retained footer");

        // Unchanged frames skip rebuilding the footer.
        render(&app);
        render(&app);
        assert_eq!(chat_footer_builds(), builds1);

        // Typing into the composer draft must not rebuild the retained footer.
        drop(app.update(Message::ChatUi(Action::Composer(
            target,
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert('x')),
        ))));
        render(&app);
        assert_eq!(
            chat_footer_builds(),
            builds1,
            "typing in composer must not rebuild chat footer"
        );

        // Opening the model picker switches cleanly to live mode; closing it
        // rebuilds the retained footer cleanly.
        drop(app.update(Message::ChatUi(Action::ModelPicker(target, true))));
        render(&app);
        assert_eq!(chat_footer_builds(), builds1);
        drop(app.update(Message::ChatUi(Action::ModelPicker(target, false))));
        render(&app);
        assert_eq!(chat_footer_builds(), builds1 + 1);

        // Toggling a status bar preference invalidates the retained footer.
        app.settings.composer_status_bar.branch = !app.settings.composer_status_bar.branch;
        render(&app);
        assert_eq!(chat_footer_builds(), builds1 + 2);
    }
}
