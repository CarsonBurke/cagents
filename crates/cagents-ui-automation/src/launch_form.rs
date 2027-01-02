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

    /// What `provider` offers to runs that may go to any of `accounts`, by
    /// those whose own list is known: a model has the efforts that every one
    /// listing it has.
    pub fn shared(&self, provider: Provider, accounts: &[&AccountId]) -> Cow<'_, [Model]> {
        let mut lists = accounts
            .iter()
            .filter_map(|account| self.accounts.get(*account))
            .map(Vec::as_slice);
        let Some(first) = lists.next() else {
            return Cow::Borrowed(self.of(provider, None));
        };
        let mut shared = Cow::Borrowed(first);
        for list in lists {
            for model in shared.to_mut() {
                if let Some(listed) = list.iter().find(|listed| listed.id == model.id) {
                    model
                        .reasoning
                        .retain(|effort| listed.reasoning.contains(effort));
                }
            }
            let added: Vec<_> = list
                .iter()
                .filter(|listed| !shared.iter().any(|model| model.id == listed.id))
                .cloned()
                .collect();
            shared.to_mut().extend(added);
        }
        shared
    }

    /// What a chat calls `provider`'s `model`: as any list has it, or by its
    /// ID.
    pub fn label<'a>(&'a self, provider: Provider, model: &'a str) -> Cow<'a, str> {
        let accounts = self
            .accounts
            .iter()
            .filter(|(account, _)| provider_of(account) == Some(provider))
            .map(|(_, models)| models);
        let lists = self.latest.get(&provider).into_iter().chain(accounts);
        resolve_model_label(provider, model, lists.map(Vec::as_slice))
    }
}

/// Whose models a form offers: a provider's, on an account where one is
/// known.
pub type ModelSource = (Provider, Option<AccountId>);

pub(crate) fn provider_of(id: &AccountId) -> Option<Provider> {
    let (provider, _) = id.as_str().split_once('/')?;
    Provider::ALL
        .into_iter()
        .find(|candidate| candidate.executable() == provider)
}

/// Reasoning effort suffixes an ACP combined model identifier may carry when a
/// cached catalog entry does not list its levels yet.
const KNOWN_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "minimal", "none"];

/// The human model name and, where `model` was a combined ACP model+effort
/// identifier such as `gemini-4-neon-xhigh`, the split effort token.
pub fn resolve_model_label_parts<'a>(
    provider: Provider,
    model: &'a str,
    catalogs: impl IntoIterator<Item = &'a [Model]>,
) -> (Cow<'a, str>, Option<&'a str>) {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return (Cow::Borrowed(trimmed), None);
    }
    let lists: Vec<&'a [Model]> = catalogs.into_iter().collect();
    for models in &lists {
        if let Some(listed) = crate::chat::draft_model::listed(models, trimmed) {
            return (Cow::Borrowed(&listed.label), None);
        }
        if trimmed.eq_ignore_ascii_case("default")
            && let Some(listed) = models.iter().find(|entry| entry.id == "default")
        {
            return (Cow::Borrowed(&listed.label), None);
        }
    }
    if provider.speaks_acp() {
        for models in &lists {
            for listed in *models {
                if listed.id == "default" {
                    continue;
                }
                let matches_base = |base: &str| base.eq_ignore_ascii_case(&listed.id);
                let split = if !listed.reasoning.is_empty() {
                    crate::chat::acp_levels::split(trimmed, &listed.reasoning, matches_base)
                } else {
                    crate::chat::acp_levels::split(trimmed, KNOWN_EFFORTS, matches_base)
                };
                if let Some((_, level)) = split {
                    return (Cow::Borrowed(&listed.label), Some(level));
                }
            }
        }
    }
    (Cow::Borrowed(trimmed), None)
}

/// The human name `catalogs` give `model` on `provider`, or `model` itself
/// when no catalog names it.
pub fn resolve_model_label<'a>(
    provider: Provider,
    model: &'a str,
    catalogs: impl IntoIterator<Item = &'a [Model]>,
) -> Cow<'a, str> {
    match resolve_model_label_parts(provider, model, catalogs) {
        (label, Some(level)) => Cow::Owned(format!("{label} · {}", effort_label(level))),
        (label, None) => label,
    }
}

/// Provider identifiers stay in the protocol; people see these names everywhere.
/// An identifier not known here, such as Codex's `ultra`, reads as the others
/// do. An ACP agent's levels can be worded for people already.
pub fn effort_label(effort: &str) -> Cow<'_, str> {
    if let Some(name) = common_effort(effort) {
        return name.into();
    }
    if effort
        .bytes()
        .any(|byte| !byte.is_ascii_lowercase() && !matches!(byte, b'-' | b'_'))
    {
        return effort.into();
    }
    let mut words = effort.replace(['-', '_'], " ");
    if let Some(first) = words.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    words.into()
}

/// What a level most providers offer is called. Its name says what it is for.
pub fn common_effort(effort: &str) -> Option<&'static str> {
    Some(match effort {
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra high",
        "max" => "Max",
        "minimal" => "Minimal",
        "none" => "None",
        _ => return None,
    })
}

/// The providers saved agent work can start, in the order the editors list
/// them: those with native chat, which every saved launch runs as.
pub const PROVIDERS: [Provider; Provider::DISPLAY_ORDER.len()] = Provider::DISPLAY_ORDER;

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

/// What is chosen while the agent's own default is.
pub const DEFAULT: &str = "Default";

/// The model and reasoning effort chosen for one provider. The model is the
/// provider's default while empty.
#[derive(Debug, Clone, Default)]
pub struct ModelSelection {
    pub model: String,
    /// Whether the model is typed rather than chosen from the catalog.
    pub custom: bool,
    pub effort: Option<String>,
    /// The model and effort it was opened with, which its provider may list
    /// otherwise by now.
    kept: Option<(String, Option<String>)>,
}

/// What it was opened with isn't part of what is chosen.
impl PartialEq for ModelSelection {
    fn eq(&self, other: &Self) -> bool {
        (&self.model, self.custom, &self.effort) == (&other.model, other.custom, &other.effort)
    }
}

impl Eq for ModelSelection {}

impl ModelSelection {
    /// A saved choice, reopened as it was saved.
    pub fn saved(model: Option<&str>, effort: Option<&str>) -> Self {
        let model = model.unwrap_or_default().to_owned();
        let effort = effort.map(str::to_owned);
        Self {
            kept: Some((model.clone(), effort.clone())),
            model,
            custom: false,
            effort,
        }
    }

    /// A choice as it was last left unsaved, in the form of this one.
    pub fn resumed(self, model: String, custom: bool, effort: Option<String>) -> Self {
        Self {
            model,
            custom,
            effort,
            kept: self.kept,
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
        let same = !self.custom
            && match &choice {
                ModelChoice::Default => self.model.trim().is_empty(),
                ModelChoice::Listed(id) => self.model.trim() == id,
                ModelChoice::Custom => false,
            };
        if same {
            return;
        }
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
        // composer. The efforts of one that isn't listed are unknown, so it
        // keeps its own.
        let offered = match self.listed(models) {
            Some(model) => self
                .effort
                .as_ref()
                .is_some_and(|effort| model.reasoning.contains(effort)),
            None => self.custom || !self.model.trim().is_empty(),
        };
        if !offered {
            self.effort = None;
        }
    }

    /// Refuses a typed model left empty, and an effort the listed model does
    /// not offer, by name. A typed model's efforts are the provider's to
    /// check, and what was saved before stays as it is on the account it was
    /// saved for. On another, `moved`, an effort it doesn't offer would run as
    /// a lower one or be refused, by its provider. The `models` are those of
    /// the account called `on`, where a run may go to several.
    pub fn check(&self, models: &[Model], moved: bool, on: Option<&str>) -> Result<(), String> {
        if self.custom && self.model.trim().is_empty() {
            return Err("Enter the model’s ID, or choose a model from the list".into());
        }
        let as_saved = self
            .kept
            .as_ref()
            .is_some_and(|(model, effort)| *model == self.model && *effort == self.effort);
        if as_saved && !moved {
            return Ok(());
        }
        match (self.listed(models), &self.effort) {
            (Some(model), Some(effort)) if !model.reasoning.contains(effort) => Err(format!(
                "{} doesn’t offer {} effort{}. Choose {}Default.",
                model.label,
                effort_label(effort),
                on.map(|account| format!(" on {account}"))
                    .unwrap_or_default(),
                if model.reasoning.is_empty() {
                    ""
                } else {
                    "another, or "
                }
            )),
            _ => Ok(()),
        }
    }

    /// What the model is chosen among, by name, and which of those it has: the
    /// default, the `models` listed, as the composer offers them, the one it
    /// has where that isn't listed, by what `named` calls it, and a typed ID.
    pub(crate) fn model_options<'a>(
        &'a self,
        models: &[Model],
        named: impl Fn(&'a str) -> Cow<'a, str>,
    ) -> (Vec<String>, Vec<ModelChoice>, usize) {
        let chosen = self.model.trim();
        let mut labels = vec![DEFAULT.to_owned()];
        let mut choices = vec![ModelChoice::Default];
        for model in models {
            if model.repeats(models, &[chosen]) {
                continue;
            }
            labels.push(model.label.clone());
            choices.push(ModelChoice::Listed(model.id.clone()));
        }
        if !self.custom && !chosen.is_empty() && self.listed(models).is_none() {
            let label = named(chosen).into_owned();
            // An alias goes by its ID beside the model it stands for.
            let taken = labels.contains(&label);
            labels.push(if taken { chosen.to_owned() } else { label });
            choices.push(ModelChoice::Listed(chosen.to_owned()));
        }
        labels.push("Another model".to_owned());
        choices.push(ModelChoice::Custom);
        let selected = if self.custom {
            choices.len() - 1
        } else {
            choices
                .iter()
                .position(|choice| matches!(choice, ModelChoice::Listed(id) if id == chosen))
                .unwrap_or_default()
        };
        (labels, choices, selected)
    }

    /// Chooses among [`Self::model_options`].
    pub fn model_select<'a, 'n, Message: Clone + 'static>(
        &'n self,
        models: &[Model],
        named: impl Fn(&'n str) -> Cow<'n, str>,
        choose: impl Fn(ModelChoice) -> Message + Send + Sync + 'static,
    ) -> Select<'a, String, Message> {
        let (labels, choices, selected) = self.model_options(models, named);
        crate::ui_controls::field::select(labels, Some(selected), move |index| {
            choose(choices[index].clone())
        })
        .name("Model")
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
        models: &[Model],
        named: impl Fn(&'a str) -> Cow<'a, str>,
        choose: impl Fn(ModelChoice) -> Message + Send + Sync + 'static,
        typed: impl Fn(String) -> Message + 'static,
    ) -> Element<'a, Message> {
        let select = self.model_select(models, named, choose);
        widget::column::with_children(vec![row("Model", select)])
            .spacing(space::XS)
            .push_maybe(self.custom.then(|| {
                crate::ui_controls::field::text("The model's ID", &self.model)
                    .name("Model ID")
                    .on_input(typed)
            }))
            .into()
    }

    /// [`Self::effort_select`] as a form's row.
    pub fn effort_picker<'a, Message: Clone + 'static>(
        &'a self,
        models: &[Model],
        choose: impl Fn(Option<String>) -> Message + Send + Sync + 'static,
    ) -> Option<Element<'a, Message>> {
        Some(row("Reasoning effort", self.effort_select(models, choose)?))
    }
}
