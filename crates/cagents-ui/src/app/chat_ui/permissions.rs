//! The permissions surface is anchored to the footer so a blocked tool is
//! reachable even when its transcript entry has scrolled out of view.
use super::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Blocked,
    Rules,
    Environment,
}

pub(super) struct Form {
    pub page: Page,
    pub rule: String,
    pub behavior: chat::PermissionBehavior,
    pub environment: String,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            page: Page::Blocked,
            rule: String::new(),
            behavior: chat::PermissionBehavior::Allow,
            environment: String::new(),
        }
    }
}

fn source_label(source: &str) -> &str {
    match source {
        "flagSettings" => "This chat",
        "userSettings" => "Account settings",
        "projectSettings" => "Project settings",
        "localSettings" => "Local project settings",
        "policySettings" | "managedSettings" => "Managed policy",
        _ => source,
    }
}

pub(super) fn retry_draft(denial: &chat::PermissionDenial) -> Option<String> {
    let input = denial.tool_input.as_ref()?;
    Some(chat::quotation::retry(&denial.tool_name, input))
}

/// What the agent was blocked from, for the footer. A permission it asks for
/// is not: its request stands above the composer.
pub(super) fn notice(snapshot: &Snapshot) -> Option<String> {
    match snapshot.permission_denials.as_slice() {
        [] => None,
        [denial] => Some(format!(
            "{} blocked",
            Runtime::short_description(&tool_title::Title::unread(&denial.tool_name).label, 24)
        )),
        denials => Some(format!("{} permission blocks", denials.len())),
    }
}

fn page_control_id(card: CardId, page: Page) -> widget::Id {
    card_control_id(card, &format!("chat-permission-page-{page:?}"))
}

fn denial_control_id(card: CardId, tool: &str, retry: bool) -> widget::Id {
    card_control_id(
        card,
        &format!(
            "chat-permission-{}-{tool}",
            if retry { "retry" } else { "dismiss" }
        ),
    )
}

/// The surface width below which the page tabs tighten their insets.
const COMPACT_TABS: f32 = 360.0;

/// Why a control can't act: the conversation can't take a change now.
pub(super) const UNAVAILABLE: &str = "The chat can't take changes right now";

impl Runtime {
    /// The enabled controls in the Blocked page's visual order. Settings
    /// pages use ordinary traversal through their editable fields instead.
    pub(super) fn permission_controls(&self, enabled: bool) -> Vec<widget::Id> {
        let card = self.target.card;
        let mut controls = vec![card_control_id(card, "chat-permission-close")];
        if self.session.launch.provider == Provider::Claude && !self.is_draft() {
            controls.extend(
                [Page::Blocked, Page::Rules, Page::Environment]
                    .map(|page| page_control_id(card, page)),
            );
        }
        if enabled {
            for request in self
                .snapshot
                .requests
                .iter()
                .filter(|request| request.kind == chat::RequestKind::Approval)
            {
                let card = self.request_cards.get(&request.id);
                controls.extend(
                    view::ordered_answers(request)
                        .into_iter()
                        .map(|choice| view::answer_control_id(self.target, card, choice)),
                );
            }
            for denial in self.snapshot.permission_denials.iter().rev() {
                if denial.tool_input.is_some() {
                    controls.push(denial_control_id(card, &denial.tool_use_id, true));
                }
                controls.push(denial_control_id(card, &denial.tool_use_id, false));
            }
            if !self.permission_change_waits_for_turn() {
                controls.extend(
                    self.snapshot
                        .capabilities
                        .permission_modes
                        .iter()
                        .map(|mode| card_control_id(card, &format!("chat-permission-mode-{mode}"))),
                );
            }
        }
        controls
    }
    /// What went wrong with this conversation's permissions, of the errors it
    /// reports. The others, such as a turn that failed, the chat itself says.
    fn permission_error(&self) -> Option<&str> {
        self.reported_errors().find(|error| {
            chat::failure::permission::is_reported(error)
                || self.commands.permission_error() == Some(*error)
        })
    }
    /// The conversation's permissions popover. `prompt_answering` says
    /// which automation answers its approvals, as the transcript's prompts
    /// say.
    pub(super) fn permissions_view<'a>(
        &'a self,
        enabled: bool,
        width: f32,
        prompt_answering: Option<crate::prompt_answering_ui::SessionReview>,
        default_footer: Option<make_default::DefaultFooter>,
    ) -> Element<'a, Message> {
        let target = self.target;
        let snapshot = &self.snapshot;
        let blocked_count = snapshot
            .requests
            .iter()
            .filter(|request| request.kind == chat::RequestKind::Approval)
            .count()
            + snapshot.permission_denials.len();
        let mut content = vec![
            widget::container(
                widget::row::with_children(vec![
                    design::heading("Permissions").width(Length::Fill).into(),
                    crate::ui_controls::icon_button(Icon::Close, "Close permissions")
                        .compact()
                        .id(card_control_id(target.card, "chat-permission-close"))
                        .on_press(
                            self.picker_close(
                                super::PERMISSION_PICKER_CONTROL,
                                Action::PermissionPicker(target, false),
                            )
                            .dismiss(),
                        )
                        .tone(crate::design::Tone::Themed(crate::design::muted_icon_color))
                        .into(),
                ])
                .align_y(Alignment::Center),
            )
            .padding(iced::Padding {
                top: space::S,
                right: space::XXS,
                bottom: 0.0,
                left: design::POPOVER_ROW_INSET_X,
            })
            .into(),
        ];
        if let Some(error) = self.permission_error() {
            content.push(
                widget::container(
                    design::caption(error)
                        .class(cosmic::theme::Text::Custom(design::destructive_text)),
                )
                .padding([0.0, design::POPOVER_ROW_INSET_X])
                .into(),
            );
        }
        if self.commands.awaiting_permissions() {
            content.push(
                widget::container(design::caption("Waiting for the agent to confirm…"))
                    .padding([0.0, design::POPOVER_ROW_INSET_X])
                    .into(),
            );
        }
        if self.session.launch.provider == Provider::Claude && !self.is_draft() {
            // Name the first page for what it actually holds (`Mode`, plus a
            // count pill when approvals or blocks need attention) so opening
            // permissions never shows a `Blocked` tab over `Permission mode`.
            let mode_count = (blocked_count > 0).then(|| Cow::Owned(blocked_count.to_string()));
            // Told to assistive technology rather than in tooltips, which
            // would be drawn over the choices beneath the tabs.
            content.push(crate::ui_controls::segmented_full_width(
                [
                    (
                        Page::Blocked,
                        "Mode",
                        "Permissions and blocked actions",
                        mode_count,
                    ),
                    (Page::Rules, "Rules", "Tool rules for this chat", None),
                    (
                        Page::Environment,
                        "Auto context",
                        "Context for Auto's safety review",
                        None,
                    ),
                ]
                .into_iter()
                .map(|(page, label, description, count)| {
                    let selected = self.permissions_form.page == page;
                    crate::ui_controls::Segment::new(label, selected)
                        .count_maybe(count)
                        .description(description)
                        .id(page_control_id(target.card, page))
                        .on_press(action(Action::PermissionPage(target, page)))
                })
                .collect(),
                width < COMPACT_TABS,
            ));
        }
        if self.permissions_form.page != Page::Blocked {
            content.extend(self.permission_settings_view(enabled));
            return permissions_surface(content, width, target.card);
        }
        let approvals: Vec<_> = snapshot
            .requests
            .iter()
            .filter(|request| request.kind == chat::RequestKind::Approval)
            .collect();
        for request in approvals {
            content.push(
                self.with_keys_resting(
                    view::RequestCard {
                        card: self.request_cards.get(&request.id),
                        available: enabled,
                        settling: self.request_cards.settling(),
                        surface: view::RequestSurface::Permissions,
                        prompt_answering: prompt_answering
                            .as_ref()
                            .and_then(|review| review.note(&request.id)),
                        directory: self.working_directory(),
                        files: self.patch_place(),
                        width,
                        ceiling: view::REQUEST_CEILING,
                        theme: self.syntax_theme,
                        ..view::RequestCard::new(
                            target,
                            self.answer_context(),
                            request,
                            &self.answers,
                        )
                    }
                    .view(),
                ),
            );
        }
        self.denial_inputs.borrow_mut().retain(|id, _| {
            snapshot
                .permission_denials
                .iter()
                .any(|denial| denial.tool_use_id == *id)
        });
        for denial in snapshot.permission_denials.iter().rev() {
            let mut details = vec![
                design::body(format!(
                    "{} blocked",
                    tool_title::Title::unread(&denial.tool_name).label
                ))
                .into(),
                view::body(if denial.reason.is_empty() {
                    format!(
                        "{} did not provide a denial reason.",
                        self.session.launch.provider.label()
                    )
                } else {
                    denial.reason.clone()
                }),
            ];
            if let Some(agent) = &denial.agent_id {
                details.push(design::caption(self.denial_agent(agent)).into());
            }
            if let Some(input) = &denial.tool_input {
                details.push(
                    // The input is on the denial's card, which is the
                    // component fill of the surface it sits on.
                    widget::container(crate::interaction::overflow_fade_y(
                        widget::scrollable(
                            widget::container(view::body(
                                self.denial_input(&denial.tool_use_id, input).to_string(),
                            ))
                            .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                        )
                        .direction(iced::widget::scrollable::Direction::Vertical(
                            design::scrollbar(),
                        ))
                        .height(Length::Shrink),
                        design::component_base,
                    ))
                    .max_height(140)
                    .into(),
                );
            } else {
                details.push(design::caption("The input wasn't recorded. Find the tool in the chat before you allow a retry.").into());
            }
            details.push(
                widget::row::with_children(vec![
                    crate::ui_controls::button::secondary("Review retry")
                        .id(denial_control_id(target.card, &denial.tool_use_id, true))
                        .disabled_reason(if enabled {
                            "The input wasn't recorded"
                        } else {
                            UNAVAILABLE
                        })
                        .on_press_maybe((enabled && denial.tool_input.is_some()).then(|| {
                            action(Action::PermissionRetry(target, denial.tool_use_id.clone()))
                        }))
                        .into(),
                    crate::ui_controls::button::quiet("Dismiss")
                        .id(denial_control_id(target.card, &denial.tool_use_id, false))
                        .disabled_reason(UNAVAILABLE)
                        .on_press_maybe(enabled.then(|| {
                            action(Action::PermissionDismiss(
                                target,
                                denial.tool_use_id.clone(),
                            ))
                        }))
                        .into(),
                ])
                .spacing(step::GAP_S)
                .into(),
            );
            content.push(
                widget::container(widget::column::with_children(details).spacing(step::GAP_S))
                    .padding(step::GAP_S)
                    .class(cosmic::theme::Container::Card)
                    .into(),
            );
        }
        if !snapshot.permission_denials.is_empty() {
            content.push(design::caption("Review retry adds the exact action to your draft. Send it to authorize a retry. Deny rules and hard safety blocks still apply.").into());
        }
        if !snapshot.capabilities.permission_modes.is_empty() {
            // Sets the modes apart from the requests and blocks above them.
            // Alone, they are what the popover's own title names.
            if blocked_count > 0 {
                content.push(
                    widget::container(design::popover_section_label("What the agent may do"))
                        .padding(iced::Padding {
                            top: space::XXS,
                            right: design::POPOVER_ROW_INSET_X,
                            bottom: 0.0,
                            left: design::POPOVER_ROW_INSET_X,
                        })
                        .into(),
                );
            }
            let waits_for_turn = self.permission_change_waits_for_turn();
            if waits_for_turn {
                content.push(
                    widget::container(
                        design::caption(self.permission_change_turn_refusal()).width(Length::Fill),
                    )
                    .padding([0.0, design::POPOVER_ROW_INSET_X])
                    .into(),
                );
            }
            let chosen = self.chosen_permission_mode();
            let modes = snapshot.capabilities.permission_modes.iter().map(|mode| {
                let current = chosen == Some(mode.as_str());
                crate::ui_controls::option_row(chat::permission_mode::label(
                    self.session.launch.provider,
                    mode,
                ))
                .description(chat::permission_mode::description(
                    self.session.launch.provider,
                    mode,
                ))
                .id(card_control_id(
                    target.card,
                    &format!("chat-permission-mode-{mode}"),
                ))
                .selected(current)
                .on_press_maybe(
                    (enabled && !waits_for_turn)
                        .then(|| action(Action::PermissionMode(target, mode.clone()))),
                )
                .into()
            });
            content.push(crate::ui_controls::pointer_moves_focus(
                widget::column::with_children(modes.collect::<Vec<_>>())
                    .spacing(design::POPOVER_ROW_GAP),
            ));
            if let Some(footer) = default_footer {
                content.push(design::horizontal_rule());
                content.push(footer.view(target));
            }
        }
        permissions_surface(content, width, target.card)
    }

    /// The subagent a block stopped, as the inspector's Agents section
    /// names it. The provider addresses it by an ID, which is not a name
    /// the person knows.
    pub(super) fn denial_agent(&self, agent: &str) -> String {
        match self.listed_agent_name(agent) {
            Some(name) => format!("Subagent: {name}"),
            None => "From a subagent".into(),
        }
    }

    /// A blocked call's input as lines to read; the retry draft keeps the
    /// exact JSON, so authorizing a retry loses nothing.
    pub(super) fn denial_input(&self, id: &str, input: &str) -> Arc<str> {
        self.denial_inputs
            .borrow_mut()
            .entry(id.to_owned())
            .or_insert_with(|| super::tool_text::tool_input(input).0.into())
            .clone()
    }

    /// What stands in the permission settings' place while Claude hasn't
    /// reported them. Opening the picker asks a running chat for them, but
    /// starts no chat that rests: that is for the person to press.
    fn unloaded_permission_settings(&self, enabled: bool) -> Vec<Element<'_, Message>> {
        let target = self.target;
        let loading = self.commands.permission_settings_coming()
            || matches!(
                &self.idle_resume,
                Some((_, IdleResumeAction::Command(command)))
                    if commands::reports_permission_settings(command)
            );
        let loadable = loading || (enabled && self.snapshot.read_only_reason.is_none());
        let state = if !loadable {
            "Permission settings can be loaded once this chat is running."
        } else if self.provider_stopped() {
            "Permission settings aren't loaded. Loading them starts Claude again, as a message would."
        } else {
            "Permission settings aren't loaded."
        };
        let mut content = vec![design::caption(state).width(Length::Fill).into()];
        if loadable {
            content.push(
                crate::ui_controls::button::secondary("Load settings")
                    .instead("Loading…", loading)
                    .id(card_control_id(target.card, "chat-permission-load"))
                    .on_press_maybe(
                        (!loading)
                            .then(|| action(Action::Command(target, Command::RefreshPermissions))),
                    )
                    .into(),
            );
        }
        content
    }

    fn permission_settings_view(&self, enabled: bool) -> Vec<Element<'_, Message>> {
        let target = self.target;
        let form = &self.permissions_form;
        let Some(settings) = &self.snapshot.permissions else {
            return self.unloaded_permission_settings(enabled);
        };
        // Read again whenever the picker opens and whenever the window is
        // returned to while it is open, as after editing a settings file.
        let mut content = vec![
            design::caption("Changes apply to this running chat. Rules from account, project and managed settings remain in effect.")
                .width(Length::Fill)
                .into(),
        ];
        if form.page == Page::Rules {
            content.push(design::caption("Rules request Allow, Ask or Deny for matching tools. Deny and Ask take precedence; Auto may still review shell commands.").into());
            content.push(crate::ui_controls::segmented_compact(
                [
                    chat::PermissionBehavior::Allow,
                    chat::PermissionBehavior::Ask,
                    chat::PermissionBehavior::Deny,
                ]
                .into_iter()
                .map(|behavior| {
                    crate::ui_controls::Segment::new(behavior.as_str(), form.behavior == behavior)
                        .on_press(action(Action::PermissionBehavior(target, behavior)))
                })
                .collect(),
            ));
            content.push(
                crate::ui_controls::field::text(
                    "e.g. Bash(npm test) or WebFetch(domain:example.com)",
                    form.rule.as_str(),
                )
                .on_input(move |text| action(Action::PermissionRuleText(target, text)))
                .into(),
            );
            content.push(
                crate::ui_controls::button::secondary("Add rule for this chat")
                    .icon(crate::ui_controls::Icon::Plus)
                    .disabled_reason(if enabled {
                        "Type a rule first"
                    } else {
                        UNAVAILABLE
                    })
                    .on_press_maybe((enabled && !form.rule.trim().is_empty()).then(|| {
                        action(Action::PermissionSetting(
                            target,
                            chat::PermissionSettingsUpdate::AddRule {
                                behavior: form.behavior,
                                rule: form.rule.trim().into(),
                            },
                        ))
                    }))
                    .into(),
            );
            if settings.rules.is_empty() {
                content.push(design::caption("No explicit tool rules.").into());
            }
            for rule in &settings.rules {
                let mut row = vec![
                    widget::column::with_children(vec![
                        view::body(format!("{} · {}", rule.behavior.as_str(), rule.rule)),
                        design::caption(source_label(&rule.source))
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .into(),
                    ])
                    .width(Length::Fill)
                    .into(),
                ];
                if rule.source == "flagSettings" {
                    row.push(
                        crate::ui_controls::icon_button(
                            crate::ui_controls::Icon::Delete,
                            format!("Remove rule {}", rule.rule),
                        )
                        .disabled_reason(UNAVAILABLE)
                        .on_press_maybe(enabled.then(|| {
                            action(Action::PermissionSetting(
                                target,
                                chat::PermissionSettingsUpdate::RemoveRule {
                                    behavior: rule.behavior,
                                    rule: rule.rule.clone(),
                                },
                            ))
                        }))
                        .into(),
                    );
                }
                content.push(
                    widget::row::with_children(row)
                        .spacing(step::GAP_S)
                        .align_y(Alignment::Center)
                        .into(),
                );
            }
        } else {
            content.push(design::caption("Tell Auto which repositories, services or destinations belong to your environment. This adds context to its safety review; hard blocks still apply.").into());
            content.push(
                crate::ui_controls::field::text(
                    "e.g. Source control: github.com/my-org and its repositories",
                    form.environment.as_str(),
                )
                .on_input(move |text| action(Action::PermissionEnvironmentText(target, text)))
                .into(),
            );
            content.push(
                crate::ui_controls::button::secondary("Add context for this chat")
                    .icon(crate::ui_controls::Icon::Plus)
                    .disabled_reason(if enabled {
                        "Describe the environment first"
                    } else {
                        UNAVAILABLE
                    })
                    .on_press_maybe((enabled && !form.environment.trim().is_empty()).then(|| {
                        action(Action::PermissionSetting(
                            target,
                            chat::PermissionSettingsUpdate::AddEnvironment {
                                text: form.environment.trim().into(),
                            },
                        ))
                    }))
                    .into(),
            );
            if settings.environment.is_empty() {
                content.push(design::caption("No custom environment context is listed.").into());
            }
            for entry in &settings.environment {
                let mut row = vec![
                    widget::column::with_children(vec![
                        view::body(entry.text.as_str()),
                        design::caption(source_label(&entry.source))
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .into(),
                    ])
                    .width(Length::Fill)
                    .into(),
                ];
                if entry.source == "flagSettings" {
                    row.push(
                        crate::ui_controls::icon_button(
                            crate::ui_controls::Icon::Delete,
                            "Remove context",
                        )
                        .name(format!("Remove context {}", entry.text))
                        .disabled_reason(UNAVAILABLE)
                        .on_press_maybe(enabled.then(|| {
                            action(Action::PermissionSetting(
                                target,
                                chat::PermissionSettingsUpdate::RemoveEnvironment {
                                    text: entry.text.clone(),
                                },
                            ))
                        }))
                        .into(),
                    );
                }
                content.push(
                    widget::row::with_children(row)
                        .spacing(step::GAP_S)
                        .align_y(Alignment::Center)
                        .into(),
                );
            }
        }
        content
    }
}

impl Runtime {
    /// Whether this conversation's permission settings are read from its
    /// provider: a running Claude conversation's are.
    pub(super) fn reads_permission_settings(&self) -> bool {
        self.session.launch.provider == Provider::Claude && !self.is_draft()
    }
}

impl Cagents {
    /// Reads again the permission settings each open picker shows, as when
    /// the window is returned to: they may have been changed in a settings
    /// file meanwhile, which Claude reports only when asked.
    pub(in crate::app) fn reread_open_permission_settings(&mut self) -> Task<Message> {
        let targets: Vec<Target> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => Some(runtime.target),
                _ => None,
            })
            .collect();
        Task::batch(
            targets
                .into_iter()
                .map(|target| self.reread_permission_settings(target)),
        )
    }

    /// Reads again the permission settings `target`'s picker shows, if it is
    /// open where it can be seen, as when its chat is shown again.
    pub(in crate::app) fn reread_permission_settings(&mut self, target: Target) -> Task<Message> {
        let shown = self.chat_runtime(target).is_some_and(|runtime| {
            runtime.permission_picker && runtime.is_visible() && runtime.reads_permission_settings()
        });
        if shown {
            self.chat_send(target, Command::RefreshPermissions, false)
        } else {
            Task::none()
        }
    }
}

fn permissions_surface(
    content: Vec<Element<'_, Message>>,
    width: f32,
    card: CardId,
) -> Element<'_, Message> {
    widget::container(crate::ui_controls::popover_scroll(
        widget::column::with_children(content).spacing(design::POPOVER_SECTION_GAP),
        card_control_id(card, "chat-permissions-scroll"),
        440.0,
        space::XXS,
    ))
    .width(crate::ui_controls::scrolling_width(
        width.clamp(1.0, design::PERMISSIONS_POPOVER_WIDTH),
    ))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denial() -> chat::PermissionDenial {
        chat::PermissionDenial {
            tool_use_id: "blocked".into(),
            tool_name: "Bash".into(),
            tool_input: Some(serde_json::json!({"command":"git push origin topic"}).to_string()),
            reason: "Denied by Auto".into(),
            reason_type: Some("classifier".into()),
            agent_id: None,
        }
    }

    /// The panel says what went wrong with the permissions, whichever way it
    /// was reported, and leaves a turn's failure to the chat.
    #[test]
    fn the_panel_shows_only_errors_of_permissions() {
        use super::super::tests::{chat_runtime, live_app_for, publish, settle};
        use chat::failure::{permission, setting};
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("permissions"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        app.chat_runtime_mut(target)
            .unwrap()
            .set_visible(true)
            .unwrap();
        let shows = |app: &Cagents, error: &str| {
            let runtime = chat_runtime(app, card);
            assert!(runtime.reported_errors().any(|reported| reported == error));
            let mut panel = runtime.permissions_view(true, 520.0, None, None);
            super::super::test_support::texts(&mut panel, iced::Size::new(520.0, 1600.0))
                .iter()
                .any(|text| text == error)
        };

        let overloaded = "API Error: 529 overloaded_error";
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.ready = true;
            snapshot.error = Some(overloaded.into());
        });
        assert!(!shows(&app, overloaded));

        // What the chat host reports of permissions, though this window
        // asked for no change, as when the chat is open in another one.
        for reported in [
            permission::change_failed("no such rule"),
            permission::read_failed("no reply"),
            permission::change_unconfirmed(),
            permission::change_unread("settings file is busy"),
            permission::not_applied("permission rule"),
            permission::not_removed("permission rule"),
            permission::mode_refused("unavailable"),
            permission::mode_not_entered("YOLO", "not as root"),
            permission::mode_not_saved("disk full"),
            permission::mode_unprotected("disk full"),
            setting::not_changed("Muse", setting::MODE, "onRequest", "unavailable"),
        ] {
            publish(&mut app, target, &handle, |snapshot| {
                snapshot.error = Some(reported.clone());
            });
            assert!(shows(&app, &reported), "{reported}");
        }
        let model = setting::not_changed("Muse", "model", "spark", "unavailable");
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.error = Some(model.clone());
        });
        assert!(!shows(&app, &model));

        // A mode refused in the provider's own words alone.
        publish(&mut app, target, &handle, |snapshot| snapshot.error = None);
        let mode = Command::SetPermissionMode {
            mode: "acceptEdits".into(),
        };
        drop(app.chat_send(target, mode, false));
        settle(&mut app, card, Ok(()));
        let refused = "Your organization manages the permission mode";
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.error = Some(refused.into());
        });
        assert!(shows(&app, refused));

        // A change nobody answered, or a press of Load settings, until
        // something else fails the same way.
        let unanswered = chat::failure::COMMAND_UNACKNOWLEDGED;
        let rule = Command::UpdatePermissionSettings {
            update: chat::PermissionSettingsUpdate::AddRule {
                behavior: chat::PermissionBehavior::Allow,
                rule: "Bash(ls)".into(),
            },
        };
        for command in [rule, Command::RefreshPermissions] {
            drop(app.chat_send(target, command.clone(), false));
            settle(&mut app, card, Err(unanswered.into()));
            assert!(shows(&app, unanswered), "{command:?}");
            drop(app.chat_send(target, Command::Compact, false));
            settle(&mut app, card, Err(unanswered.into()));
            assert!(!shows(&app, unanswered), "{command:?}");
        }
    }

    #[test]
    fn retry_requires_exact_input_and_never_runs_a_tool() {
        let mut blocked = denial();
        let draft = retry_draft(&blocked).unwrap();
        assert!(draft.contains("git push origin topic"));
        assert!(draft.starts_with("I authorize retrying this exact Bash action"));
        assert!(
            chat::asked::Message::new(0, &draft)
                .quoted
                .contains("git push")
        );
        blocked.tool_input = None;
        assert_eq!(retry_draft(&blocked), None);
    }

    #[test]
    fn the_footer_tells_blocks_and_leaves_what_is_asked_to_its_request() {
        let mut snapshot = Snapshot {
            permission_denials: vec![denial()],
            ..Snapshot::default()
        };
        assert_eq!(notice(&snapshot).as_deref(), Some("Bash blocked"));
        snapshot.busy = true;
        assert_eq!(notice(&snapshot).as_deref(), Some("Bash blocked"));
        snapshot.requests.push(chat::Request {
            kind: crate::chat::RequestKind::Approval,
            id: "approval".into(),
            title: "Allow Bash?".into(),
            description: String::new(),
            fields: vec![],
            actions: vec![],
            subject: None,
        });
        assert_eq!(notice(&snapshot).as_deref(), Some("Bash blocked"));
        snapshot.permission_denials.clear();
        for kind in [chat::RequestKind::Question, chat::RequestKind::Consent] {
            snapshot.requests[0].kind = kind;
            assert!(!super::super::permissions_available(&snapshot));
        }
        snapshot.requests[0].kind = chat::RequestKind::Approval;
        snapshot.requests[0].fields.push(chat::Field {
            id: "scope".into(),
            label: "Scope".into(),
            description: String::new(),
            choices: vec![],
            multiple: false,
            secret: false,
            initial: String::new(),
            choices_only: false,
        });
        assert_eq!(notice(&snapshot), None, "its card says it");
        assert!(super::super::permissions_available(&snapshot));
    }

    /// A block names its tool as the timeline does, not by the provider's
    /// wire name for it.
    #[test]
    fn a_block_names_an_integration_tool_as_the_timeline_does() {
        let mut blocked = denial();
        blocked.tool_name = "mcp__linear__get_issue".into();
        let snapshot = Snapshot {
            permission_denials: vec![blocked],
            ..Snapshot::default()
        };
        assert_eq!(
            notice(&snapshot).as_deref(),
            Some("Linear: get issue blocked")
        );
    }
}
