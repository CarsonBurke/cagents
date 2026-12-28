//! The form sections shared by the editors that save agent work to start
//! later, automations and saved commands: a titled section, the model and
//! reasoning effort chosen for a provider from the catalog the chat composer
//! lists, and the permissions it can start with.
use crate::{
    account::AccountId,
    agent::Provider,
    chat::{Model, permission_mode},
    design::space,
    ui_controls::select::Select,
};
use cosmic::{Element, iced::Length, widget};
use std::{borrow::Cow, collections::BTreeMap};

/// The models a saved launch can choose from: the catalogs the chat composer
/// offers.
#[derive(Debug, Clone, Default)]
pub struct Models {
    /// What each provider last listed, on any account. One absent here has not
    /// listed any yet.
    pub latest: BTreeMap<Provider, Vec<Model>>,
    /// What each account offers, where that is known.
    pub accounts: BTreeMap<AccountId, Vec<Model>>,
}

impl Models {
    /// What `provider` offers on `account`, or lists at all while the account
    /// or its own list is unknown.
    pub fn of(&self, provider: Provider, account: Option<&AccountId>) -> &[Model] {
        account
            .and_then(|account| self.accounts.get(account))
            .or_else(|| self.latest.get(&provider))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

/// Provider identifiers stay in the protocol; people see these names everywhere.
pub fn effort_label(effort: &str) -> Cow<'_, str> {
    match effort {
        "low" => "Low".into(),
        "medium" => "Medium".into(),
        "high" => "High".into(),
        "xhigh" => "Extra high".into(),
        "max" => "Max".into(),
        "minimal" => "Minimal".into(),
        "none" => "None".into(),
        _ => effort.into(),
    }
}

/// The providers saved agent work can start, in the order the editors list
/// them: those with native chat, which every saved launch runs as.
pub const PROVIDERS: [Provider; 5] = [
    Provider::Claude,
    Provider::Codex,
    Provider::Antigravity,
    Provider::Muse,
    Provider::Omp,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelChoice {
    Default,
    Listed(String),
    Custom,
}

/// The permissions an agent of `provider` can start with, as a launch names
/// them: the agent's own default first, as an empty one. Those of `kept`, the
/// saved and the chosen one, stay offered when they aren't among them.
pub fn permission_choices<'a>(
    provider: Provider,
    kept: impl IntoIterator<Item = &'a String>,
) -> Vec<String> {
    let mut choices = vec![String::new()];
    choices.extend(permission_mode::unattended_modes(provider));
    for mode in kept {
        if choices.contains(mode) {
            continue;
        }
        // Another spelling of one offered takes its place, so that what was
        // saved stays as it was.
        let meaning = permission_mode::meaning(provider, mode);
        match choices.iter_mut().find(|choice| choice.as_str() == meaning) {
            Some(choice) => choice.clone_from(mode),
            None => choices.push(mode.clone()),
        }
    }
    choices
}

/// A titled group of a form's fields on a raised surface, with a line under
/// the title unless `subtitle` is empty.
pub fn section<'a, Message: 'a>(
    title: &'static str,
    subtitle: &'static str,
    content: Element<'a, Message>,
) -> Element<'a, Message> {
    let mut rows = vec![crate::design::heading(title).into()];
    if !subtitle.is_empty() {
        rows.push(crate::design::caption(subtitle).into());
    }
    rows.extend([crate::design::horizontal_rule(), content]);
    widget::container(widget::column::with_children(rows).spacing(space::M))
        .padding(space::L)
        .width(Length::Fill)
        .class(crate::design::surface(
            Some(crate::design::raised),
            [crate::design::RADIUS_M; 4],
            false,
        ))
        .into()
}

/// One choice of a form: its name, and the control at the end of the line, or
/// beneath the name where the line can't hold both.
pub fn row<'a, Message: 'a>(
    label: impl Into<std::borrow::Cow<'a, str>> + 'a,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::ui_controls::labeled_controls(crate::design::body(label), [control.into()])
        .min_label(ROW_LABEL_MIN)
        .label_gap(space::M)
        .into()
}

/// The narrowest a [`row`]'s name may become beside its control.
const ROW_LABEL_MIN: f32 = 96.0;

/// The width of a field typed into at the end of a [`row`].
const ROW_FIELD_WIDTH: f32 = crate::settings_widgets::TEXT_INPUT_WIDTH;

/// What is chosen while the agent's own default is.
pub const DEFAULT: &str = "Default";

/// The model and reasoning effort chosen for one provider. The model is the
/// provider's default while empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelSelection {
    pub model: String,
    /// Whether the model is typed rather than chosen from the catalog.
    pub custom: bool,
    pub effort: Option<String>,
}

impl ModelSelection {
    /// A saved choice, reopened as it was saved.
    pub fn saved(model: Option<&str>, effort: Option<&str>) -> Self {
        Self {
            model: model.unwrap_or_default().to_owned(),
            custom: false,
            effort: effort.map(str::to_owned),
        }
    }

    /// The model as saved: none for the provider's default.
    pub fn model(&self) -> Option<String> {
        let model = self.model.trim();
        (!model.is_empty()).then(|| model.to_owned())
    }

    /// The listed model this selection names, whose efforts it chooses among.
    pub fn listed<'a>(&self, models: &'a [Model]) -> Option<&'a Model> {
        let id = self.model.trim();
        models.iter().find(|model| model.id == id)
    }

    /// Whether the model is a typed ID: chosen as one, or saved as one `models`
    /// doesn't list.
    pub fn is_custom(&self, models: &[Model]) -> bool {
        self.custom || (!self.model.trim().is_empty() && self.listed(models).is_none())
    }

    /// The efforts the picker offers: the listed model's own, as the chat
    /// composer offers them, and a saved effort it does not list, which stays
    /// visible so that it can be reviewed and cleared.
    pub fn efforts(&self, models: &[Model]) -> Vec<String> {
        let mut efforts = self
            .listed(models)
            .map(|model| model.reasoning.clone())
            .unwrap_or_default();
        if let Some(effort) = &self.effort
            && !efforts.contains(effort)
        {
            efforts.push(effort.clone());
        }
        efforts
    }

    pub fn choose(&mut self, choice: ModelChoice, models: &[Model]) {
        match choice {
            ModelChoice::Default => {
                self.model.clear();
                self.custom = false;
            }
            ModelChoice::Listed(id) => {
                self.model = id;
                self.custom = false;
            }
            ModelChoice::Custom => self.custom = true,
        }
        // An effort carries over to a model that offers it, as it does in the
        // composer. A typed model's efforts are unknown, so it keeps its own.
        let offered = match self.listed(models) {
            Some(model) => self
                .effort
                .as_ref()
                .is_some_and(|effort| model.reasoning.contains(effort)),
            None => self.is_custom(models),
        };
        if !offered {
            self.effort = None;
        }
    }

    /// Refuses an effort the listed model does not offer, by name. A typed
    /// model's efforts are the provider's to check.
    pub fn check(&self, models: &[Model]) -> Result<(), String> {
        match (self.listed(models), &self.effort) {
            (Some(model), Some(effort)) if !model.reasoning.contains(effort) => Err(format!(
                "{} does not offer the {effort} reasoning effort; choose one it lists",
                model.label
            )),
            _ => Ok(()),
        }
    }

    /// Chooses among the listed models, as the composer offers them, or a typed
    /// ID for one it does not list. Nothing is offered before a provider has
    /// listed any: the model is typed.
    pub fn model_select<'a, Message: Clone + 'static>(
        &self,
        models: &[Model],
        choose: impl Fn(ModelChoice) -> Message + Send + Sync + 'static,
    ) -> Option<Select<'a, String, Message>> {
        if models.is_empty() {
            return None;
        }
        let labels = std::iter::once(DEFAULT.to_owned())
            .chain(models.iter().map(|model| model.label.clone()))
            .chain(std::iter::once("Another model…".to_owned()))
            .collect::<Vec<_>>();
        let selected = if self.is_custom(models) {
            labels.len() - 1
        } else {
            self.listed(models)
                .and_then(|model| models.iter().position(|entry| entry.id == model.id))
                .map_or(0, |index| index + 1)
        };
        let ids = models
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>();
        Some(
            crate::ui_controls::field::select(labels, Some(selected), move |index| {
                choose(match index {
                    0 => ModelChoice::Default,
                    index => ids
                        .get(index - 1)
                        .cloned()
                        .map_or(ModelChoice::Custom, ModelChoice::Listed),
                })
            })
            .name("Model"),
        )
    }

    /// Chooses among the efforts the chosen model advertises. The provider
    /// default, or a model that advertises none, runs at the provider's
    /// default effort, and leaves nothing to choose.
    pub fn effort_select<'a, Message: Clone + 'static>(
        &self,
        models: &[Model],
        choose: impl Fn(Option<String>) -> Message + Send + Sync + 'static,
    ) -> Option<Select<'a, String, Message>> {
        let efforts = self.efforts(models);
        if efforts.is_empty() {
            return None;
        }
        let selected = self
            .effort
            .as_ref()
            .and_then(|effort| efforts.iter().position(|entry| entry == effort))
            .map_or(0, |index| index + 1);
        let labels = std::iter::once(DEFAULT.to_owned())
            .chain(
                efforts
                    .iter()
                    .map(|effort| effort_label(effort).into_owned()),
            )
            .collect::<Vec<_>>();
        Some(
            crate::ui_controls::field::select(labels, Some(selected), move |index| {
                choose(
                    index
                        .checked_sub(1)
                        .and_then(|index| efforts.get(index).cloned()),
                )
            })
            .name("Reasoning effort"),
        )
    }

    /// [`Self::model_select`] as a form's row, with the field a model is typed
    /// into where it is typed.
    pub fn model_picker<'a, Message: Clone + 'static>(
        &'a self,
        models: &'a [Model],
        choose: impl Fn(ModelChoice) -> Message + Send + Sync + 'static,
        typed: impl Fn(String) -> Message + 'static,
    ) -> Element<'a, Message> {
        let Some(select) = self.model_select(models, choose) else {
            return row(
                "Model",
                widget::container(
                    crate::ui_controls::field::text(DEFAULT, &self.model)
                        .name("Model")
                        .on_input(typed),
                )
                .width(ROW_FIELD_WIDTH),
            );
        };
        let mut column =
            widget::column::with_children(vec![row("Model", select)]).spacing(space::XS);
        if self.is_custom(models) {
            column = column.push(
                crate::ui_controls::field::text("The model's ID", &self.model).on_input(typed),
            );
        }
        column.into()
    }

    /// [`Self::effort_select`] as a form's row.
    pub fn effort_picker<'a, Message: Clone + 'static>(
        &'a self,
        models: &'a [Model],
        choose: impl Fn(Option<String>) -> Message + Send + Sync + 'static,
    ) -> Option<Element<'a, Message>> {
        Some(row("Reasoning effort", self.effort_select(models, choose)?))
    }
}
