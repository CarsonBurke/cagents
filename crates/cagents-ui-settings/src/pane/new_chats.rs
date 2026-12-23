//! What new chats start with (#7755): what was used last or choices that
//! stay put, and for each agent its model, effort and permissions.
//!
//! The application resolves what is shown ([`NewChats`]); this only draws it.

use cagents::{agent::Provider, new_agents::Unavailable, settings::StartWith};
use cagents_ui_kit::{
    design::{self, space},
    interaction,
    settings_widgets::{Group, Setting, field as setting_field, group as settings_group},
    sidebar,
    ui_controls::{self, CHOICE_RADIO_WIDTH, Choice},
};
use cosmic::{
    Element,
    iced::{self, Alignment, Length},
    widget,
};

use super::{Action, SettingsField};

/// What the New chats settings show.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewChats {
    pub start_with: StartWith,
    pub agents: Vec<NewChatsAgent>,
    pub scope: NewChatsScope,
}

/// Whose choices are shown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NewChatsScope {
    /// This computer's, for the chats it runs.
    #[default]
    Computer,
    /// This computer's, for the chats a device's window starts on the device.
    Window,
    /// The named device's own, which only it can change.
    Device(String),
}

/// One agent's row.
#[derive(Debug, Clone, PartialEq)]
pub struct NewChatsAgent {
    pub provider: Provider,
    /// Whether new chats start on it: chosen, or standing in for the chosen
    /// one.
    pub start: Choice,
    /// Why it can't start a chat now, and what happens meanwhile.
    pub problem: Option<(Unavailable, String)>,
    pub model: NewChatsChoice,
    /// Empty where the model has no effort to choose.
    pub effort: NewChatsChoice,
    /// Empty where the agent has no permissions to choose.
    pub permission_mode: NewChatsChoice,
    /// What was replaced, or what the choice allows, to be said beneath.
    pub warnings: Vec<String>,
}

/// One dropdown: the values it offers, `None` being the agent's own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewChatsChoice {
    pub values: Vec<(Option<String>, String)>,
    /// The value new chats use, or none where the person has to choose.
    pub selected: Option<usize>,
}

/// A change to what new chats start with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewChatsAction {
    StartWith(StartWith),
    Agent(Provider),
    /// A model, or `None` for the agent's default.
    Model(Provider, Option<String>),
    Effort(Provider, Option<String>),
    /// A permission mode, or `None` for the agent's own setting.
    PermissionMode(Provider, Option<String>),
}

/// Searchable words every setting of the group answers to.
const KEYWORDS: &str = "new chat conversation default agent model effort reasoning permission mode \
                        new_agents chat_model_preferences chat_permission_modes";

/// Where a row's text starts beneath its name, past the icon.
const NAME_INSET: f32 = design::ROW_ICON_SIZE as f32 + space::S;

pub(super) fn group<'a>(chats: &NewChats) -> Group<'a, Action> {
    let detail = match chats.scope {
        NewChatsScope::Computer => {
            "What a chat on this computer starts with. You can change it in any chat."
        }
        NewChatsScope::Window => {
            "What a chat you start in this window starts with. You can change it in any chat."
        }
        NewChatsScope::Device(_) => {
            "What a chat on this device starts with. You can change it in any chat."
        }
    };
    let editable = !matches!(chats.scope, NewChatsScope::Device(_));
    let mut settings = Vec::new();
    if editable {
        settings.push(start_with(chats));
    }
    settings.push(agents(chats));
    settings_group("New chats", detail, settings)
}

fn start_with<'a>(chats: &NewChats) -> Setting<'a, Action> {
    let window = chats.scope == NewChatsScope::Window;
    let choices = [
        (
            StartWith::LastUsed,
            "What you used last",
            if window {
                "Changing the agent, model or permissions in a chat changes what the next one starts with, here and on this computer."
            } else {
                "Changing the agent, model or permissions in a chat changes what the next one starts with, here and on your phone. Permissions that let an agent act without asking stay in the chats on this computer. Comments and the command line use each agent’s own settings."
            },
        ),
        (
            StartWith::Fixed,
            "The choices below",
            if window {
                "Changing them in a chat changes that chat only. Chats on this computer use them too."
            } else {
                "Changing them in a chat changes that chat only. Chats you start on your phone, from a comment or from the command line use them too."
            },
        ),
    ];
    let buttons = choices.into_iter().map(|(value, title, detail)| {
        let selected = value == chats.start_with;
        let choice = if selected {
            Choice::Chosen
        } else {
            Choice::Off
        };
        interaction::radio(
            widget::button::custom(
                widget::row::with_children(vec![
                    ui_controls::choice_mark(choice),
                    widget::column::with_children(vec![
                        design::body(title).width(Length::Fill).into(),
                        design::description(detail).into(),
                    ])
                    .width(Length::Fill)
                    .into(),
                ])
                .spacing(space::S),
            )
            .name(title)
            .description(detail)
            .id(widget::Id::new(format!("settings-new-chats-{value:?}")))
            .class(sidebar::sidebar_button_style(selected))
            .selected(selected)
            .padding(space::S)
            .height(Length::Shrink)
            .width(Length::Fill)
            .on_press(Action::NewChats(NewChatsAction::StartWith(value))),
            selected,
        )
    });
    setting_field(
        "Start new chats with",
        "",
        widget::column::with_children(buttons.collect::<Vec<_>>())
            .spacing(space::XS)
            .width(Length::Fill)
            .into(),
    )
    .keywords(format!(
        "{KEYWORDS} what you used last the choices below remember phone comment command line"
    ))
}

fn agents<'a>(chats: &NewChats) -> Setting<'a, Action> {
    let caption = match (&chats.scope, chats.start_with) {
        (NewChatsScope::Device(device), _) => {
            format!("These are {device}’s choices. Change them in cagents on {device}.")
        }
        (_, StartWith::LastUsed) => {
            "The agent you used last, with what you last chose for it.".into()
        }
        (_, StartWith::Fixed) => {
            "Models and permissions apply whenever a new chat uses that agent.".into()
        }
    };
    let editable =
        chats.start_with == StartWith::Fixed && !matches!(chats.scope, NewChatsScope::Device(_));
    let mut rows: Vec<Element<'a, Action>> = Vec::with_capacity(chats.agents.len() * 2);
    for agent in &chats.agents {
        if !rows.is_empty() {
            rows.push(design::horizontal_rule());
        }
        rows.push(row(agent, chats.start_with, editable));
    }
    let list: Element<'a, Action> = if rows.is_empty() {
        problem(
            "No agent here can start a chat. Install one, or turn one on.".into(),
            open_accounts("settings-new-chats-none"),
        )
    } else {
        widget::container(widget::column::with_children(rows).width(Length::Fill))
            .class(design::surface(
                Some(design::component_base),
                [design::RADIUS_M; 4],
                true,
            ))
            .width(Length::Fill)
            .into()
    };
    let names = chats
        .agents
        .iter()
        .map(|agent| agent.provider.label())
        .collect::<Vec<_>>()
        .join(" ");
    setting_field(
        "New chats start on",
        "",
        widget::column::with_children(vec![design::description(caption).into(), list])
            .spacing(space::S)
            .width(Length::Fill)
            .into(),
    )
    .keywords(format!("{KEYWORDS} {names} used last"))
}

/// One agent: whether new chats start on it, what stops it from starting
/// one, and what it starts with.
fn row<'a>(agent: &NewChatsAgent, start_with: StartWith, editable: bool) -> Element<'a, Action> {
    let provider = agent.provider;
    let label = provider.label();
    let mut heading: Vec<Element<'a, Action>> = Vec::new();
    let mut inset = space::M + NAME_INSET;
    if editable {
        heading.push(ui_controls::choice_radio(
            agent.start,
            format!("Start new chats on {label}"),
            Some(Action::NewChats(NewChatsAction::Agent(provider))),
        ));
        inset = space::XS + CHOICE_RADIO_WIDTH + space::XS + NAME_INSET;
    }
    heading.push(
        widget::row::with_children(vec![
            widget::icon(ui_controls::provider_icon(provider))
                .size(design::ROW_ICON_SIZE)
                .into(),
            design::heading(label).width(Length::Fill).into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .into(),
    );
    if !editable && agent.start == Choice::Chosen {
        heading.push(
            design::description(match start_with {
                StartWith::LastUsed => "Used last",
                StartWith::Fixed => "New chats start here",
            })
            .width(Length::Shrink)
            .into(),
        );
    }
    let mut body: Vec<Element<'a, Action>> = Vec::new();
    if let Some((why, text)) = &agent.problem {
        body.push(problem(text.clone(), fix(provider, *why)));
    }
    if editable {
        body.push(
            widget::row::with_children(dropdowns(agent))
                .spacing(space::S)
                .wrap()
                .into(),
        );
    } else {
        let line = [&agent.model, &agent.effort, &agent.permission_mode]
            .into_iter()
            .filter_map(|choice| choice.values.get(choice.selected?))
            .map(|(_, label)| label.as_str())
            .collect::<Vec<_>>()
            .join(" · ");
        body.push(design::description(line).into());
    }
    body.extend(agent.warnings.iter().map(|warning| {
        design::description(warning.clone())
            .class(cosmic::theme::Text::Custom(design::warning_text))
            .into()
    }));
    widget::column::with_children(vec![
        widget::container(
            widget::row::with_children(heading)
                .spacing(space::XS)
                .align_y(Alignment::Center),
        )
        .padding(iced::Padding::ZERO.right(space::M).left(if editable {
            space::XS
        } else {
            space::M
        }))
        .center_y(Length::Fixed(design::DENSE_ROW_HEIGHT))
        .into(),
        widget::container(
            widget::column::with_children(body)
                .spacing(space::S)
                .width(Length::Fill),
        )
        .padding(iced::Padding::ZERO.right(space::M).left(inset))
        .into(),
    ])
    .spacing(space::XS)
    .padding([space::S, 0.0])
    .width(Length::Fill)
    .into()
}

fn dropdowns<'a>(agent: &NewChatsAgent) -> Vec<Element<'a, Action>> {
    let provider = agent.provider;
    let select = |name: &str,
                  choice: &NewChatsChoice,
                  placeholder: &'static str,
                  action: fn(Provider, Option<String>) -> NewChatsAction| {
        if choice.values.is_empty() {
            return None;
        }
        let (values, labels): (Vec<_>, Vec<_>) = choice.values.iter().cloned().unzip();
        Some(
            ui_controls::field::select(labels, choice.selected, move |index| {
                Action::NewChats(action(provider, values.get(index).cloned().flatten()))
            })
            .placeholder(placeholder)
            .id(widget::Id::new(format!(
                "settings-new-chats-{provider:?}-{name}"
            )))
            .into(),
        )
    };
    [
        select(
            "model",
            &agent.model,
            "Choose a model",
            NewChatsAction::Model,
        ),
        select(
            "effort",
            &agent.effort,
            "Choose an effort",
            NewChatsAction::Effort,
        ),
        select(
            "permissions",
            &agent.permission_mode,
            "Choose permissions",
            NewChatsAction::PermissionMode,
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// What lets `provider` start a chat again after `why`.
fn fix<'a>(provider: Provider, why: Unavailable) -> Element<'a, Action> {
    let id = format!("settings-new-chats-fix-{provider:?}");
    match why {
        Unavailable::TurnedOff => ui_controls::button::secondary("Turn on")
            .name(format!("Turn on {}", provider.label()))
            .id(widget::Id::new(id))
            .on_press(Action::SettingsChanged {
                field: SettingsField::UseProvider(provider),
                value: true.to_string(),
            })
            .into(),
        Unavailable::NotInstalled | Unavailable::SignedOut => open_accounts(id),
    }
}

fn open_accounts<'a>(id: impl Into<std::borrow::Cow<'static, str>>) -> Element<'a, Action> {
    ui_controls::button::secondary("Open Accounts")
        .id(widget::Id::new(id))
        .on_press(Action::OpenAccounts)
        .into()
}

/// A problem beside what fixes it, or above it where there is no room.
fn problem<'a>(text: String, fix: Element<'a, Action>) -> Element<'a, Action> {
    ui_controls::labeled_controls(design::body(text), [fix])
        .min_label(180.0)
        .label_gap(space::S)
        .into()
}
