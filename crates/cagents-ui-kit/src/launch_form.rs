//! The form sections shared by the editors that save agent work to start
//! later, automations and saved commands: a titled section, and the model and
//! reasoning effort chosen for a provider from the catalog the chat composer
//! lists.
use crate::{agent::Provider, chat::Model, design::space};
use cosmic::{Element, iced::Length, widget};
use std::collections::BTreeMap;

/// The models each provider last listed: the catalog the chat composer
/// offers. A provider absent here has not listed any yet.
pub type Models = BTreeMap<Provider, Vec<Model>>;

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
    pub fn listed<'a>(&self, provider: Provider, models: &'a Models) -> Option<&'a Model> {
        let id = self.model.trim();
        models.get(&provider)?.iter().find(|model| model.id == id)
    }

    /// Whether the model is a typed ID: chosen as one, or saved as one the
    /// provider does not list.
    pub fn is_custom(&self, provider: Provider, models: &Models) -> bool {
        self.custom || (!self.model.trim().is_empty() && self.listed(provider, models).is_none())
    }

    /// The efforts the picker offers: the listed model's own, as the chat
    /// composer offers them, and a saved effort it does not list, which stays
    /// visible so that it can be reviewed and cleared.
    pub fn efforts(&self, provider: Provider, models: &Models) -> Vec<String> {
        let mut efforts = self
            .listed(provider, models)
            .map(|model| model.reasoning.clone())
            .unwrap_or_default();
        if let Some(effort) = &self.effort
            && !efforts.contains(effort)
        {
            efforts.push(effort.clone());
        }
        efforts
    }

    pub fn choose(&mut self, choice: ModelChoice, provider: Provider, models: &Models) {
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
        let offered = match self.listed(provider, models) {
            Some(model) => self
                .effort
                .as_ref()
                .is_some_and(|effort| model.reasoning.contains(effort)),
            None => self.is_custom(provider, models),
        };
        if !offered {
            self.effort = None;
        }
    }

    /// Refuses an effort the listed model does not offer, by name. A typed
    /// model's efforts are the provider's to check.
    pub fn check(&self, provider: Provider, models: &Models) -> Result<(), String> {
        match (self.listed(provider, models), &self.effort) {
            (Some(model), Some(effort)) if !model.reasoning.contains(effort) => Err(format!(
                "{} does not offer the {effort} reasoning effort; choose one it lists",
                model.label
            )),
            _ => Ok(()),
        }
    }

    /// The provider's listed models, as the composer offers them, or a typed
    /// ID for one it does not list. Before a provider has listed any, the
    /// model is typed.
    pub fn model_picker<'a, Message: Clone + 'static>(
        &'a self,
        provider: Provider,
        models: &'a Models,
        choose: impl Fn(ModelChoice) -> Message + Send + Sync + 'static,
        typed: impl Fn(String) -> Message + 'static,
    ) -> Element<'a, Message> {
        let listed = models.get(&provider).map(Vec::as_slice).unwrap_or_default();
        if listed.is_empty() {
            return widget::column::with_children(vec![
                crate::design::caption("Model").into(),
                crate::ui_controls::field::text("The agent's default", &self.model)
                    .name("Model")
                    .on_input(typed)
                    .into(),
            ])
            .spacing(space::XS)
            .into();
        }
        let custom = self.is_custom(provider, models);
        let labels = std::iter::once("The agent's default".to_owned())
            .chain(listed.iter().map(|model| model.label.clone()))
            .chain(std::iter::once("Another model…".to_owned()))
            .collect::<Vec<_>>();
        let selected = if custom {
            labels.len() - 1
        } else {
            self.listed(provider, models)
                .and_then(|model| listed.iter().position(|entry| entry.id == model.id))
                .map_or(0, |index| index + 1)
        };
        let ids = listed
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>();
        let mut column = widget::column::with_children(vec![
            crate::design::body("Model").into(),
            crate::ui_controls::field::select(labels, Some(selected), move |index| {
                choose(match index {
                    0 => ModelChoice::Default,
                    index => ids
                        .get(index - 1)
                        .cloned()
                        .map_or(ModelChoice::Custom, ModelChoice::Listed),
                })
            })
            .name("Model")
            .into(),
        ])
        .spacing(space::XS);
        if custom {
            column = column.push(
                crate::ui_controls::field::text("The model's ID", &self.model).on_input(typed),
            );
        }
        column.into()
    }

    /// The efforts the chosen model advertises. The provider default, or a
    /// model that advertises none, runs at the provider's default effort.
    pub fn effort_picker<'a, Message: Clone + 'static>(
        &'a self,
        provider: Provider,
        models: &'a Models,
        choose: impl Fn(Option<String>) -> Message + Send + Sync + 'static,
    ) -> Element<'a, Message> {
        let efforts = self.efforts(provider, models);
        if efforts.is_empty() {
            return widget::column::with_children(vec![
                crate::design::body("Reasoning effort").into(),
                crate::design::caption(if self.listed(provider, models).is_some() {
                    "This model has no choice of effort."
                } else {
                    "Choose a model from the list to pick its effort."
                })
                .into(),
            ])
            .spacing(space::XS)
            .into();
        }
        let selected = self
            .effort
            .as_ref()
            .and_then(|effort| efforts.iter().position(|entry| entry == effort))
            .map_or(0, |index| index + 1);
        let labels = std::iter::once("The agent's default".to_owned())
            .chain(efforts.iter().cloned())
            .collect::<Vec<_>>();
        widget::column::with_children(vec![
            crate::design::body("Reasoning effort").into(),
            crate::ui_controls::field::select(labels, Some(selected), move |index| {
                choose(
                    index
                        .checked_sub(1)
                        .and_then(|index| efforts.get(index).cloned()),
                )
            })
            .name("Reasoning effort")
            .into(),
        ])
        .spacing(space::XS)
        .into()
    }
}
