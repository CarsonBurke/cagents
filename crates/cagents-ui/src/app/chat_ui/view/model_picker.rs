//! Model list, reasoning effort controls, and footer model-label helpers.

use super::*;

/// Keep the provider's alias as a choice while naming the model it resolves to.
pub(in crate::app::chat_ui) fn model_choice_label(model: &chat::Model) -> Cow<'_, str> {
    if model.id == "default" {
        default_choice_label(Some(&model.label), "Default model")
    } else {
        model.label.as_str().into()
    }
}

/// How a provider's default reads wherever it can be chosen or is shown:
/// "Default" with what it resolves to, `resolved`, where the provider has
/// said, and `unknown` where it has not. Every provider's default reads
/// this one way, whether it lists the default as an alias of its own, as
/// Claude's `default` is, or only marks one of its models as the default.
pub(super) fn default_choice_label<'a>(
    resolved: Option<&'a str>,
    unknown: &'a str,
) -> Cow<'a, str> {
    match resolved {
        // A provider's own name for its default already says so.
        Some(label) if label.to_lowercase().starts_with("default") => label.into(),
        Some(label) => format!("Default ({label})").into(),
        None => unknown.into(),
    }
}

/// The model a provider advertises as its default, where it has, by the
/// name it lists it under: Codex marks one model of its list, and an ACP
/// agent reports the model it is configured with. `models` is what the
/// conversation itself lists; the catalog's own list stands in for it.
pub(in crate::app::chat_ui) fn advertised_default<'a>(
    models: &'a [chat::Model],
    catalog: Option<&'a crate::account::cache::Catalog>,
) -> Option<&'a chat::Model> {
    let catalog = catalog?;
    let id = catalog.default_model.as_deref()?;
    models
        .iter()
        .chain(&catalog.models)
        .find(|model| model.id == id)
}

/// Provider identifiers stay in the protocol; people see these names everywhere.
pub(in crate::app) fn effort_label(effort: &str) -> Cow<'_, str> {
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

/// Reasoning effort suffixes an ACP combined model identifier may carry when a
/// cached catalog entry does not list its levels yet.
const KNOWN_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "minimal", "none"];

/// The human model name and, where `model` was a combined ACP model+effort
/// identifier such as `gemini-4-neon-xhigh`, the split effort token.
pub(in crate::app) fn resolve_model_label_parts<'a>(
    provider: Provider,
    model: &'a str,
    catalogs: impl IntoIterator<Item = &'a [chat::Model]>,
) -> (Cow<'a, str>, Option<&'a str>) {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return (Cow::Borrowed(trimmed), None);
    }
    let lists: Vec<&'a [chat::Model]> = catalogs.into_iter().collect();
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
pub(in crate::app) fn resolve_model_label<'a>(
    provider: Provider,
    model: &'a str,
    catalogs: impl IntoIterator<Item = &'a [chat::Model]>,
) -> Cow<'a, str> {
    match resolve_model_label_parts(provider, model, catalogs) {
        (label, Some(level)) => Cow::Owned(format!("{label} · {}", effort_label(level))),
        (label, None) => label,
    }
}

/// Snapshot of known provider model catalogs shared with chat views so agent
/// lists and transcript cards name models of any provider in human words.
#[derive(Debug, Default)]
pub(in crate::app) struct ModelCatalogs {
    version: u64,
    by_provider: BTreeMap<Provider, Vec<chat::Model>>,
}

impl ModelCatalogs {
    pub(in crate::app) fn new(
        version: u64,
        by_provider: BTreeMap<Provider, Vec<chat::Model>>,
    ) -> Self {
        Self {
            version,
            by_provider,
        }
    }

    pub(in crate::app) fn version(&self) -> u64 {
        self.version
    }

    pub(in crate::app) fn label_parts_with<'a>(
        &'a self,
        provider: Provider,
        model: &'a str,
        extra: &'a [chat::Model],
    ) -> (Cow<'a, str>, Option<&'a str>) {
        let catalogs = (!extra.is_empty())
            .then_some(extra)
            .into_iter()
            .chain(self.by_provider.get(&provider).map(Vec::as_slice));
        resolve_model_label_parts(provider, model, catalogs)
    }

    pub(in crate::app) fn label_with<'a>(
        &'a self,
        provider: Provider,
        model: &'a str,
        extra: &'a [chat::Model],
    ) -> Cow<'a, str> {
        let catalogs = (!extra.is_empty())
            .then_some(extra)
            .into_iter()
            .chain(self.by_provider.get(&provider).map(Vec::as_slice));
        resolve_model_label(provider, model, catalogs)
    }
}

pub(super) fn reasoning_rows<'a>(
    model: &'a chat::Model,
    default: Option<&str>,
) -> Vec<(Option<&'a str>, Cow<'a, str>)> {
    let title = default.map_or_else(
        || Cow::Borrowed("Default"),
        |effort| Cow::Owned(format!("Default ({})", effort_label(effort))),
    );
    std::iter::once((None, title))
        .chain(
            model
                .reasoning
                .iter()
                .map(|effort| (Some(effort.as_str()), effort_label(effort))),
        )
        .collect()
}

pub(super) fn model_matches_active(model: &chat::Model, active: &chat::ActiveModel) -> bool {
    model.id == active.id || active.aliases.contains(&model.id)
}

pub(super) fn reasoning_default<'a>(
    snapshot: &'a chat::Snapshot,
    model: &chat::Model,
    catalog: Option<&'a crate::account::cache::Catalog>,
) -> Option<&'a str> {
    snapshot
        .active_model
        .as_ref()
        .filter(|active| model_matches_active(model, active))
        .and_then(|active| active.default_reasoning.as_deref())
        .or_else(|| catalog.and_then(|catalog| catalog.default_effort(Some(&model.id))))
}

pub(super) fn staged_model_choice(
    snapshot: &chat::Snapshot,
    chosen: ChosenModel<'_>,
) -> Option<String> {
    let active = snapshot.active_model.as_ref()?;
    let model = chosen.model(snapshot);
    let selected = model.map(|model| model.id.as_str()).or(chosen.id);
    let model_changed = selected.is_some_and(|id| id != active.id)
        && !model.is_some_and(|model| model_matches_active(model, active));
    let default = active.default_reasoning.as_deref();
    let effort_changed = chosen.reasoning.or(default) != active.reasoning.as_deref().or(default);
    let mut choices = Vec::new();
    if model_changed {
        choices.push(model.map_or_else(
            || selected.unwrap_or("Default").to_owned(),
            |model| model_choice_label(model).into_owned(),
        ));
    }
    if effort_changed {
        let label = chosen.reasoning.map_or_else(
            || "Default".to_owned(),
            |effort| effort_label(effort).into_owned(),
        );
        choices.push(format!("{label} effort"));
    }
    (!choices.is_empty()).then(|| choices.join(" · "))
}

pub(super) fn footer_model_label<'a>(
    snapshot: &'a chat::Snapshot,
    chosen: ChosenModel<'a>,
    draft: bool,
    provider: Provider,
    fit: FooterFit,
    advertised: Option<&'a chat::Model>,
    draft_default_effort: Option<&str>,
) -> Cow<'a, str> {
    let selected = chosen.model(snapshot);
    let active = (!draft).then_some(snapshot.active_model.as_ref()).flatten();
    let label = if let Some(active) = active {
        active.label.as_str().into()
    } else {
        match selected {
            Some(model) if provider == Provider::Omp && !draft => model.label.as_str().into(),
            Some(model) => model_choice_label(model),
            None => match (chosen.id, advertised) {
                (Some(id), _) => id.into(),
                // Named, it says which provider it is, as Claude's does.
                (None, Some(model)) => default_choice_label(Some(&model.label), "Default model"),
                (None, None) if fit != FooterFit::Wide => "Default model".into(),
                (None, None) => format!("{} · Default model", family_label(provider)).into(),
            },
        }
    };
    // A level the chosen model doesn't offer is not one it will run at: the
    // conversation drops it when it switches to that model. An ACP agent's
    // list names each model's levels as far as the agent has said, so a
    // model listing none is not known to offer the level; other providers'
    // lists can be missing.
    let offered = |effort: &&str| {
        selected.is_none_or(|model| {
            if model.reasoning.is_empty() {
                provider.acp().is_none()
            } else {
                model.reasoning.iter().any(|level| level == effort)
            }
        })
    };
    let chosen = (active.is_none() || provider == Provider::Omp)
        .then_some(chosen.reasoning)
        .flatten()
        .filter(offered)
        .filter(|effort| Some(*effort) != draft_default_effort);
    let effort = active.map_or(chosen, |active| {
        active
            .reasoning
            .as_deref()
            .filter(|effort| Some(*effort) != active.default_reasoning.as_deref())
    });
    match effort.filter(|effort| !effort.is_empty()) {
        Some(effort) => format!("{label} · {}", effort_label(effort)).into(),
        None => label,
    }
}

/// One row of the model list: a model, or a provider's default where it has
/// not listed any.
pub(super) struct ModelRow<'a> {
    pub(super) provider: Provider,
    pub(super) model: Option<&'a chat::Model>,
}

impl ModelRow<'_> {
    /// What choosing the row does: a draft is pointed at it, and a started
    /// conversation asked to switch to it.
    pub(super) fn choose(&self, target: Target, draft: bool) -> Message {
        let id = self.model.map(|model| model.id.clone());
        match id {
            Some(id) if !draft => action(Action::Model(target, id)),
            id => action(Action::DraftModel(target, self.provider, id)),
        }
    }
}

/// The rows `query` names in each of `offers`, grouped by provider.
///
/// A query naming a provider names every model it offers, so "claude" lists
/// Claude's models whatever they are called. A draft can also start on a
/// provider's default model, which heads its group, and is all a provider
/// that has never listed its models offers; a started conversation can only
/// switch to a model it names.
pub(super) fn model_rows<'a>(
    offers: &[Offer<'a>],
    query: &str,
    draft: bool,
) -> Vec<(Provider, Vec<ModelRow<'a>>)> {
    let needle = query.trim().to_lowercase();
    offers
        .iter()
        .filter_map(|offer| {
            // A letter alone begins too many names to mean one provider.
            let named = needle.chars().count() > 1 && names_provider(offer.provider, &needle);
            let by_name = needle.is_empty() || named || "default".starts_with(&needle);
            // The default is also found by the model it resolves to, as a
            // listed `default` alias is by its label.
            let resolves = || {
                advertised_default(offer.models, offer.catalog)
                    .is_some_and(|model| !model_hits(std::slice::from_ref(model), query).is_empty())
            };
            let default = ((draft && !offer.models.iter().any(|model| model.id == "default"))
                || offer.models.is_empty())
                && (by_name || resolves());
            let (mut rows, defaults): (Vec<ModelRow<'a>>, Vec<ModelRow<'a>>) = default
                .then_some(ModelRow {
                    provider: offer.provider,
                    model: None,
                })
                .into_iter()
                .chain(
                    model_hits(offer.models, if named { "" } else { query })
                        .into_iter()
                        .map(|model| ModelRow {
                            provider: offer.provider,
                            model: Some(model),
                        }),
                )
                // A search that names a model rather than the default puts
                // that model first, so Enter takes the model it named: the
                // default follows the provider's setting wherever it goes.
                .partition(|row| by_name || row.model.is_some_and(|model| model.id != "default"));
            rows.extend(defaults);
            (!rows.is_empty()).then_some((offer.provider, rows))
        })
        .collect()
}

/// Whether `needle`, lowercased, begins a word the reader could know
/// `provider` by: what its models are listed under, or the agent that runs
/// them.
pub(super) fn names_provider(provider: Provider, needle: &str) -> bool {
    let names: &[&str] = match provider {
        Provider::Codex => &["chatgpt", "codex", "openai"],
        Provider::Claude => &["claude", "anthropic"],
        Provider::Omp => &["other models", "omp"],
        Provider::Antigravity => &["antigravity", "agy", "gemini", "google"],
        Provider::Muse => &["muse", "meta"],
    };
    names.iter().any(|name| {
        name.starts_with(needle) || name.split(' ').any(|word| word.starts_with(needle))
    })
}

pub(super) fn picker_section_header<'a>(
    content: Element<'a, Message>,
    top: f32,
) -> Element<'a, Message> {
    widget::container(content)
        .padding(iced::Padding::from([step::GAP_XS, step::GAP_S]).top(top))
        .into()
}

pub(super) fn picker_choice_row<'a>(
    title: Cow<'a, str>,
    detail: Option<Cow<'a, str>>,
    tag: Option<Cow<'a, str>>,
    submits: bool,
    name: Cow<'a, str>,
    id: widget::Id,
    selected: bool,
    message: Message,
) -> Element<'a, Message> {
    crate::ui_controls::option_row(title)
        .description_maybe(detail)
        .tag_maybe(tag)
        .trailing_maybe(
            submits
                .then(|| crate::interaction::key_caps(&crate::interaction::KeyChord::new("Enter"))),
        )
        .name(name)
        .id(id)
        .selected(selected)
        .on_press(message)
        .into()
}

/// Whether a model's raw identifier repeats information already obvious from its
/// human-readable title (for example, `opus` under `Opus 5.5` or
/// `claude-fable-5-1` under `Fable 5.1`), so printing it as a subtitle would
/// add visual clutter without helping disambiguate the model.
pub(super) fn redundant_model_id(title: &str, id: &str) -> bool {
    if id == "default" || id.eq_ignore_ascii_case(title) {
        return true;
    }
    let tokenize = |text: &str| -> Vec<String> {
        text.split(|ch: char| !ch.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
            .map(|part| part.to_ascii_lowercase())
            .collect()
    };
    let title_parts = tokenize(title);
    let id_parts: Vec<String> = tokenize(id)
        .into_iter()
        .filter(|part| !matches!(part.as_str(), "claude" | "anthropic" | "openai"))
        .collect();
    !id_parts.is_empty()
        && id_parts
            .iter()
            .all(|part| title_parts.iter().any(|t| t == part))
}

/// Splits `"Default (Opus 5.5)"` into `("Opus 5.5", Some("Default"))` so the
/// default model renders cleanly with a subtle inline `Default` tag instead of
/// repeating `Default (Opus 5.5)` above `Opus 5.5`.
pub(in crate::app::chat_ui) fn default_display_parts(title: &str) -> Option<&str> {
    title
        .strip_prefix("Default (")
        .and_then(|rest| rest.strip_suffix(')'))
        .map(str::trim)
        .filter(|inner| !inner.is_empty())
}

/// A footer's model label with a default named only by the model it resolves
/// to, for one with room for little more: "Opus 5.5 · High" for
/// "Default (Opus 5.5) · High".
pub(super) fn without_default(label: Cow<'_, str>) -> Cow<'_, str> {
    let (model, rest) = match label.find(" · ") {
        Some(at) => label.split_at(at),
        None => (&*label, ""),
    };
    match default_display_parts(model) {
        Some(resolved) => format!("{resolved}{rest}").into(),
        None => label,
    }
}

/// The model picker's scrolling list, which starts at its top whenever what
/// it lists changes.
pub(in crate::app::chat_ui) const MODEL_LIST: &str = "chat-model-list";
/// The model picker's list box, which its search controls.
pub(super) const MODEL_OPTIONS: &str = "chat-model-options";
/// How wide a provider's tile on the model picker's rail is, and tall.
pub(super) const MODEL_RAIL_TILE: f32 = design::ROW_HEIGHT;
/// The dot on a provider with models matching a search.
pub(super) const MODEL_RAIL_DOT: f32 = 6.0;
/// How far a provider without matches recedes while searching.
pub(super) const MODEL_RAIL_DIMMED: f32 = 0.35;

/// The model picker's provider rail: one icon per provider in `offers`,
/// `browsing` marked as the one listed.
///
/// While searching, `matches` names the providers with models that match:
/// each carries a dot and the rest recede, and none is marked, because the
/// list beside the rail then holds every provider's matches.
pub(super) fn model_rail<'a>(
    target: Target,
    offers: &[Offer<'a>],
    browsing: Provider,
    matches: Option<&[Provider]>,
) -> Element<'a, Message> {
    // The rail keeps one order whichever provider the conversation is on,
    // so an icon is found where it was last time.
    let mut providers: Vec<Provider> = offers.iter().map(|offer| offer.provider).collect();
    providers.sort_by_key(|provider| MODEL_FAMILIES.iter().position(|family| family == provider));
    // A single provider has nothing to switch to; its tile only says whose
    // models these are.
    let switchable = providers.len() > 1;
    let tiles = providers.into_iter().map(|provider| {
        let selected = matches.is_none() && provider == browsing;
        let found = matches.map(|matches| matches.contains(&provider));
        let label = family_label(provider);
        let glyph: Element<'a, Message> = widget::container(
            widget::icon(crate::ui_controls::provider_icon(provider))
                .size(design::ROW_ICON_SIZE)
                .opacity(if found == Some(false) {
                    MODEL_RAIL_DIMMED
                } else {
                    1.0
                }),
        )
        .center(Length::Fill)
        .into();
        // The dot is part of the tile, so the tile stays one control that
        // assistive technology names and the pointer hovers as a whole.
        let glyph = if found == Some(true) {
            // The tile's name says what the dot marks.
            crate::ui_controls::decorative(
                iced::widget::stack![
                    glyph,
                    widget::container(
                        widget::container(
                            iced::widget::Space::new()
                                .width(MODEL_RAIL_DOT)
                                .height(MODEL_RAIL_DOT)
                        )
                        .class(cosmic::theme::Container::custom(|theme| {
                            widget::container::Style {
                                background: Some(iced::Background::Color(design::accent_color(
                                    theme,
                                ))),
                                border: iced::Border {
                                    radius: (MODEL_RAIL_DOT / 2.0).into(),
                                    ..Default::default()
                                },
                                ..Default::default()
                            }
                        }))
                    )
                    .align_right(Length::Fill)
                    .align_bottom(Length::Fill)
                    .padding(space::XS),
                ]
                .width(Length::Fill)
                .height(Length::Fill),
            )
        } else {
            glyph
        };
        let tile = widget::button::custom(glyph)
            .name(label)
            .id(card_control_id(
                target.card,
                &format!("chat-model-rail-{provider:?}"),
            ))
            .selected(selected)
            .class(crate::ui_controls::option_row_style(selected))
            .padding(0)
            .width(MODEL_RAIL_TILE)
            .height(MODEL_RAIL_TILE)
            .on_press_maybe(switchable.then(|| action(Action::ModelRail(target, provider))));
        let tile = match found {
            Some(true) => tile.description("Has matching models"),
            Some(false) => tile.description("No matching models"),
            None if selected => tile.description("Showing its models"),
            None => tile,
        };
        crate::interaction::tooltip_beside(tile, label)
    });
    crate::ui_controls::pointer_moves_focus(
        widget::column::with_children(tiles.collect::<Vec<_>>()).spacing(space::XS),
    )
}

/// What a level of reasoning effort is called on its segment, where six of
/// them share the picker's width. Its full name is [`effort_label`].
pub(super) fn effort_segment_label(effort: &str) -> Cow<'_, str> {
    match effort {
        "minimal" => "Min".into(),
        "low" => "Low".into(),
        "medium" => "Med".into(),
        "high" => "High".into(),
        "xhigh" => "XHigh".into(),
        "max" => "Max".into(),
        _ => effort_label(effort),
    }
}

/// Maximum number of reasoning choices (including Default) shown as a single
/// horizontal segmented row before switching to full-width option rows.
const REASONING_MAX_SEGMENTS: usize = 6;
/// Maximum character length for any single segment label in the horizontal row.
const REASONING_MAX_SEGMENT_LABEL_CHARS: usize = 8;
/// Maximum combined character count across all horizontal segment labels so
/// segments stay readable inside [`design::MODEL_POPUP_WIDTH`].
const REASONING_MAX_SEGMENT_TOTAL_CHARS: usize = 32;
/// Maximum height of the scrollable full-width reasoning list when a provider
/// advertises too many or too-long reasoning labels for one segmented row.
const REASONING_LIST_CEILING: f32 = 168.0;

/// Whether `rows` fit comfortably on a single horizontal segmented row inside
/// the model picker without crushing segment labels.
fn reasoning_fits_in_segments(rows: &[(Option<&str>, Cow<'_, str>)]) -> bool {
    if rows.len() > REASONING_MAX_SEGMENTS {
        return false;
    }
    let mut total_chars = 0usize;
    for (effort, _) in rows {
        let label = effort.map_or(Cow::Borrowed("Default"), effort_segment_label);
        let len = label.chars().count();
        if len > REASONING_MAX_SEGMENT_LABEL_CHARS {
            return false;
        }
        total_chars += len;
    }
    total_chars <= REASONING_MAX_SEGMENT_TOTAL_CHARS
}

/// The reasoning effort `model` offers: one row of segments when the choices
/// fit comfortably across the picker, or full-width scrollable option rows for
/// larger catalogs or long provider-defined labels. `chosen` is selected.
pub(super) fn reasoning_control<'a>(
    target: Target,
    model: &'a chat::Model,
    default: Option<&str>,
    chosen: Option<&str>,
) -> Element<'a, Message> {
    let rows = reasoning_rows(model, default);
    let choice_id = |index: usize, effort: Option<&str>| {
        card_control_id(
            target.card,
            &match effort {
                None => "chat-reasoning-choice-default".into(),
                Some(_) => format!("chat-reasoning-choice-{}", index - 1),
            },
        )
    };
    if reasoning_fits_in_segments(&rows) {
        let segments = rows
            .into_iter()
            .enumerate()
            .map(|(index, (effort, title))| {
                let selected = effort == chosen;
                let label = effort.map_or(Cow::Borrowed("Default"), effort_segment_label);
                let mut segment = crate::ui_controls::Segment::new(label, selected)
                    .name(title.clone())
                    .id(choice_id(index, effort))
                    .on_press(action(Action::Reasoning(
                        target,
                        model.id.clone(),
                        effort.map(str::to_owned),
                    )));
                // The default's segment is too narrow to say which level it is.
                if effort.is_none() && default.is_some() {
                    segment = segment.tooltip(title);
                }
                segment
            })
            .collect();
        return widget::container(crate::ui_controls::segmented_full_width(segments, true))
            .padding(design::with_vertical_rail(iced::Padding::ZERO))
            .width(Length::Fill)
            .into();
    }

    let options: Vec<Element<'a, Message>> = rows
        .into_iter()
        .enumerate()
        .map(|(index, (effort, title))| {
            let selected = effort == chosen;
            let (visible_title, tag) = match (effort, default_display_parts(title.as_ref())) {
                (None, Some(resolved)) => (
                    Cow::Owned(resolved.to_owned()),
                    Some(Cow::Borrowed("Default")),
                ),
                _ => (title.clone(), None),
            };
            picker_choice_row(
                visible_title,
                None,
                tag,
                false,
                title,
                choice_id(index, effort),
                selected,
                action(Action::Reasoning(
                    target,
                    model.id.clone(),
                    effort.map(str::to_owned),
                )),
            )
        })
        .collect();
    widget::container(crate::interaction::overflow_fade_y(
        widget::scrollable(crate::ui_controls::pointer_moves_focus(
            widget::column::with_children(options)
                .spacing(design::POPOVER_ROW_GAP)
                .padding(design::with_vertical_rail(
                    iced::Padding::ZERO.bottom(space::XS),
                )),
        ))
        .id(card_control_id(target.card, "chat-reasoning-list"))
        .direction(iced::widget::scrollable::Direction::Vertical(
            design::scrollbar(),
        ))
        .height(Length::Shrink),
        design::floating_fill,
    ))
    .max_height(REASONING_LIST_CEILING)
    .width(Length::Fill)
    .clip(true)
    .into()
}

/// The search field and the models `query` names among `offers`, under a
/// heading for each provider where there is more than one to choose from,
/// and the providers with a match.
///
/// An empty query lists `browsing`'s models alone, as the rail picked them;
/// a search spans every provider.
///
/// `current` is the provider and model the conversation is on. It stays in
/// the list and stays marked, because the first thing a reader opening this
/// wants to know is which one they are already using.
pub(super) fn model_list<'a>(
    target: Target,
    offers: &[Offer<'a>],
    draft: bool,
    current: (Provider, Option<&str>),
    query: &'a str,
    browsing: Provider,
) -> (Element<'a, Message>, Vec<Provider>) {
    let searching = !query.trim().is_empty();
    let listed_offers = if searching {
        offers
    } else {
        offers
            .iter()
            .position(|offer| offer.provider == browsing)
            .map_or(offers, |index| &offers[index..=index])
    };
    let groups = model_rows(listed_offers, query, draft);
    let matches = groups.iter().map(|(provider, _)| *provider).collect();
    // Only a search has a best match; Enter on an empty one would move the
    // conversation to whatever happens to be listed first.
    let top = groups
        .first()
        .and_then(|(_, rows)| rows.first())
        .filter(|_| searching)
        .map(|row| row.choose(target, draft));
    let headed = draft && offers.len() > 1;
    let mut enter = top.is_some();
    let mut answer = None;
    let mut seen = HashMap::<String, usize>::new();
    let mut rows: Vec<Element<'a, Message>> = Vec::new();
    if groups.is_empty() {
        rows.push(
            design::caption("No model matches that.")
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        );
    }
    for (index, (provider, models)) in groups.into_iter().enumerate() {
        if headed {
            rows.push(picker_section_header(
                widget::row::with_children(vec![
                    widget::icon(crate::ui_controls::provider_icon(provider))
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                    design::caption(family_label(provider))
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into(),
                if index == 0 {
                    step::GAP_XS
                } else {
                    step::GAP_M
                },
            ));
        }
        let offer = offers.iter().find(|offer| offer.provider == provider);
        let advertised = offer.and_then(|offer| advertised_default(offer.models, offer.catalog));
        let listed = offer.is_some_and(|offer| !offer.models.is_empty());
        // Track the model label already represented by a `Default (Opus 5.5)`
        // row so we do not immediately print a duplicate `Opus 5.5` row below
        // it while browsing (unless the conversation is explicitly pinned to
        // that non-default id or the user is actively searching).
        let default_resolved_label: Option<String> = (!searching)
            .then(|| {
                models.iter().find_map(|row| match row.model {
                    Some(model) if model.id == "default" => {
                        default_display_parts(model_choice_label(model).as_ref()).map(str::to_owned)
                    }
                    None => advertised.map(|model| model.label.clone()),
                    _ => None,
                })
            })
            .flatten();
        let explicit_default_selected = default_resolved_label.as_deref().is_some_and(|resolved| {
            models.iter().any(|row| {
                let row_selected =
                    provider == current.0 && row.model.map(|model| model.id.as_str()) == current.1;
                row_selected
                    && row.model.is_some_and(|model| {
                        model.id != "default"
                            && model_choice_label(model)
                                .as_ref()
                                .eq_ignore_ascii_case(resolved)
                    })
            })
        });
        for row in models {
            let selected =
                provider == current.0 && row.model.map(|model| model.id.as_str()) == current.1;
            let (raw_title, id) = match row.model {
                Some(model) => (model_choice_label(model), Some(model.id.as_str())),
                None => (
                    default_choice_label(
                        advertised.map(|model| model.label.as_str()),
                        "Default model",
                    ),
                    None,
                ),
            };
            let is_default_alias = matches!(id, None | Some("default"));
            if explicit_default_selected && is_default_alias && !selected {
                continue;
            }
            if !selected
                && !is_default_alias
                && default_resolved_label
                    .as_deref()
                    .is_some_and(|resolved| resolved.eq_ignore_ascii_case(raw_title.as_ref()))
            {
                continue;
            }
            let (title, tag) = match (is_default_alias, default_display_parts(raw_title.as_ref())) {
                (true, Some(resolved)) => (
                    Cow::Owned(resolved.to_owned()),
                    Some(Cow::Borrowed("Default")),
                ),
                (false, _)
                    if explicit_default_selected
                        && selected
                        && default_resolved_label.as_deref().is_some_and(|resolved| {
                            resolved.eq_ignore_ascii_case(raw_title.as_ref())
                        }) =>
                {
                    (raw_title.clone(), Some(Cow::Borrowed("Default")))
                }
                _ => (raw_title.clone(), None),
            };
            // Under a heading for each provider the default's own name
            // doesn't say whose it is; a model's name does.
            let name = match id {
                None | Some("default") if headed => {
                    Cow::Owned(format!("{} {raw_title}", family_label(provider)))
                }
                _ => raw_title.clone(),
            };
            // Show the raw model identifier only when it adds genuinely useful
            // disambiguation beyond the display title (e.g. a dated snapshot),
            // never redundant slugs like `opus` under `Opus 5.5`.
            let detail = match id {
                Some("default") => None,
                Some(id) if !redundant_model_id(title.as_ref(), id) => Some(Cow::Borrowed(id)),
                Some(_) => None,
                None if advertised.is_some() => None,
                // The agent's own settings decide, and haven't said.
                None if listed => Some(Cow::Borrowed("Whichever its settings choose")),
                None => Some(Cow::Borrowed("Its models are listed once it has run")),
            };
            // The row Enter takes shows its key, as the search's answer.
            let submits = std::mem::take(&mut enter);
            // The same node in every snapshot: the search names the row
            // Enter takes as its active descendant.
            let key = match id {
                Some(id) => format!("chat-model-choice-{provider:?}-named-{id}"),
                None => format!("chat-model-choice-{provider:?}-default"),
            };
            // A provider that lists a model twice gets a node for each row,
            // since one node in two places is a tree assistive technology
            // refuses.
            let repeat = seen.entry(key.clone()).or_insert(0);
            let control = card_option_id(
                target.card,
                &match *repeat {
                    0 => key,
                    repeat => format!("{key}#{repeat}"),
                },
            );
            *repeat += 1;
            if submits {
                answer = Some(control.clone());
            }
            // An option of the models' list box, selected when it is the
            // model the conversation is on.
            rows.push(crate::ui_controls::listbox::option(
                picker_choice_row(
                    title,
                    detail,
                    tag,
                    submits,
                    name,
                    control,
                    selected,
                    row.choose(target, draft),
                ),
                selected,
            ));
        }
    }
    let list = widget::column::with_children(vec![
        crate::ui_controls::field::search(
            if headed {
                "Search all models"
            } else {
                "Search models"
            },
            query,
        )
        .id(card_control_id(target.card, "chat-model-search"))
        .width(Length::Fill)
        .on_input(move |query| action(Action::ModelQuery(target, query)))
        // The keyboard stays in the search while it narrows the models, so
        // the search names the one Enter takes to a screen reader.
        .combobox(card_option_id(target.card, MODEL_OPTIONS), answer)
        // Enter takes the top match, which is what makes three keystrokes
        // enough to change model.
        .on_submit_maybe(top.map(|choice| move |_: String| choice.clone()))
        // The popover owns dismissal. Unfocusing on mouse-down inside a
        // model row must not remove that row before its mouse-up selects it.
        .into(),
        // Fade into the actual opaque `floating_fill` surface so scrolling
        // items disappear cleanly instead of clipping mid-glyph into the
        // footer divider.
        widget::container(crate::interaction::overflow_fade_y(
            widget::scrollable(crate::interaction::type_to_search(
                crate::ui_controls::listbox::listbox(
                    crate::ui_controls::pointer_moves_focus(
                        widget::column::with_children(rows)
                            .spacing(design::POPOVER_ROW_GAP)
                            .padding(design::with_vertical_rail(
                                iced::Padding::ZERO.bottom(space::XS),
                            )),
                    ),
                    card_option_id(target.card, MODEL_OPTIONS),
                    "Models",
                ),
                move |text| {
                    action(Action::SearchType(
                        target,
                        crate::app::chat_ui::SearchPicker::Model,
                        text,
                    ))
                },
            ))
            .id(card_control_id(target.card, MODEL_LIST))
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .height(Length::Shrink),
            design::floating_fill,
        ))
        .max_height(design::MODEL_POPUP_CEILING)
        .clip(true)
        .into(),
    ])
    .spacing(space::XS + space::XXS)
    .width(Length::Fill)
    .into();
    (list, matches)
}
