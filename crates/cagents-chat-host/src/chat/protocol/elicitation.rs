//! An agent's form for the reader to fill in: an MCP elicitation in `form`
//! mode, as ACP's `elicitation/create`, Claude's `elicitation` control
//! request and Codex's `mcpServer/elicitation/request` carry it.
//!
//! The form is MCP's restricted schema: a flat object of text, number,
//! yes/no, one-of and any-of fields. Antigravity 1.5.20 asks its
//! `ask_question` questions this way, each as a choice field `qN` with a
//! titled `oneOf` (one answer) or an `array` of titled `anyOf` items (any
//! that apply), beside an optional free-text `qN_other`. A client that does
//! not offer forms gets the same questions as numbered prose in the chat
//! instead, and the turn ends there.
//!
//! A choice field's free-text companion is shown as that question's own
//! typed answer, as the question cards of other providers take one, rather
//! than as a second question. Anything the schema says that this cannot
//! show or check is refused as a whole, so the reader is never asked to
//! fill in a form whose answer the agent would reject.
use crate::chat::{Answer, Choice, Field};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

/// The fields a form may have: more than a reader would work through, as
/// Claude's and Codex's elicitations are bounded too.
const MAX_FIELDS: usize = 32;
const MAX_CHOICES: usize = 64;
/// The suffix Antigravity names a question's free-text answer by.
const WRITE_IN: &str = "_other";

/// A form as the agent asked for it, kept to turn the reader's answers into
/// the content the agent expects.
#[derive(Debug)]
pub(super) struct Form {
    fields: Vec<FormField>,
    required: BTreeSet<String>,
}

#[derive(Debug)]
struct FormField {
    /// The property the answer is sent as.
    id: String,
    label: String,
    kind: Kind,
    /// The property a typed answer to a choice field is sent as.
    write_in: Option<String>,
}

#[derive(Debug)]
enum Kind {
    Text {
        min: Option<u64>,
        max: Option<u64>,
        format: Option<Format>,
    },
    Number {
        integer: bool,
        min: Option<f64>,
        max: Option<f64>,
    },
    Boolean,
    One(Vec<Offer>),
    Many {
        choices: Vec<Offer>,
        min: Option<u64>,
        max: Option<u64>,
    },
}

/// The text formats MCP's restricted schema names, each checked as the
/// agent would before taking the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Email,
    Uri,
    Date,
    DateTime,
}

impl Format {
    fn read(name: &str) -> Option<Self> {
        Some(match name {
            "email" => Self::Email,
            "uri" => Self::Uri,
            "date" => Self::Date,
            "date-time" => Self::DateTime,
            _ => return None,
        })
    }

    fn accepts(self, text: &str) -> bool {
        match self {
            Self::Email => text.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty()
                    && domain.contains('.')
                    && !domain.starts_with('.')
                    && !domain.ends_with('.')
                    && !domain.contains('@')
                    && !text.contains(char::is_whitespace)
            }),
            Self::Uri => url::Url::parse(text).is_ok(),
            Self::Date => text.parse::<jiff::civil::Date>().is_ok(),
            Self::DateTime => text.parse::<jiff::Timestamp>().is_ok(),
        }
    }

    /// What the answer must be, for the reader.
    fn noun(self) -> &'static str {
        match self {
            Self::Email => "an email address",
            Self::Uri => "a web address, such as https://example.com",
            Self::Date => "a date, such as 2026-03-31",
            Self::DateTime => "a date and time with its zone, such as 2026-03-31T09:30:00Z",
        }
    }
}

/// One of a choice field's answers: the identifier the reader's choice is
/// known by, and the value the agent named it by. The reader's choice is
/// known by its label, so that typing an answer can only pick a choice by
/// saying what it says: Antigravity names its choices `1`, `2` and `3`, and
/// a typed "2" is an answer of its own, not the second choice.
#[derive(Debug)]
struct Offer {
    shown: String,
    value: String,
}

/// Whether `message` only counts the questions, as Antigravity's "The agent
/// has a question." and "The agent has 2 questions." do: each field carries
/// its own question, so the count tells the reader nothing.
pub(super) fn counts_questions(message: &str) -> bool {
    let Some(count) = message
        .strip_prefix("The agent has ")
        .and_then(|rest| rest.strip_suffix('.'))
    else {
        return false;
    };
    count == "a question"
        || count.strip_suffix(" questions").is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// Whose form it is, which decides how its fields are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    /// An ACP agent's, Antigravity's among them: a choice field's optional
    /// `_other` companion is that question's typed answer.
    Acp,
    /// Any other MCP server's: each property is a question of its own,
    /// whatever it is named.
    Mcp,
}

/// Reads `schema` as a form, and the fields the reader is shown for it.
pub(super) fn form(schema: &Value, dialect: Dialect) -> Result<(Form, Vec<Field>), String> {
    let object = schema.as_object().ok_or("the form is not an object")?;
    if schema["type"].as_str() != Some("object") {
        return Err("the form is not an object".into());
    }
    if let Some(key) = object.keys().find(|key| {
        !matches!(
            key.as_str(),
            "type"
                | "properties"
                | "required"
                | "additionalProperties"
                | "title"
                | "description"
                | "$schema"
        )
    }) {
        return Err(format!("the form says {key:?}, which cagents cannot check"));
    }
    // A form without fields only asks to go ahead, as an MCP tool call's
    // approval may: it is accepted with empty content.
    let empty = Map::new();
    let properties = match &schema["properties"] {
        Value::Null => &empty,
        properties => properties
            .as_object()
            .ok_or("the form's fields are not an object")?,
    };
    if properties.len() > MAX_FIELDS {
        return Err(format!(
            "the form has {} fields, more than cagents shows",
            properties.len()
        ));
    }
    let required = match object.get("required") {
        None => BTreeSet::new(),
        Some(required) => required
            .as_array()
            .ok_or("the form's required fields are not a list")?
            .iter()
            .map(|key| {
                key.as_str()
                    .filter(|key| properties.contains_key(*key))
                    .map(str::to_owned)
                    .ok_or_else(|| format!("the form requires an unknown field {key}"))
            })
            .collect::<Result<_, _>>()?,
    };
    let mut parsed = Vec::with_capacity(properties.len());
    for (id, property) in properties {
        parsed.push((id.as_str(), property, field(id, property)?));
    }
    // A choice field's optional free-text companion is its typed answer.
    let write_ins: BTreeSet<&str> = parsed
        .iter()
        .filter(|_| dialect == Dialect::Acp)
        .filter_map(|(id, property, (_, kind))| {
            let base = id.strip_suffix(WRITE_IN)?;
            let chooses = parsed.iter().any(|(other, _, (_, kind))| {
                *other == base && matches!(kind, Kind::One(_) | Kind::Many { .. })
            });
            (chooses
                && matches!(
                    kind,
                    Kind::Text {
                        min: None,
                        max: None,
                        format: None,
                    }
                )
                && property.get("default").is_none()
                && !required.contains(*id))
            .then_some(*id)
        })
        .collect();
    let mut fields = Vec::new();
    let mut shown = Vec::new();
    for (id, _, (mut view, kind)) in parsed {
        if write_ins.contains(id) {
            continue;
        }
        let write_in = format!("{id}{WRITE_IN}");
        let write_in = write_ins.contains(write_in.as_str()).then_some(write_in);
        // Only a choice field's companion takes typed text beside its choices.
        view.choices_only = !view.choices.is_empty() && write_in.is_none();
        fields.push(FormField {
            id: id.to_owned(),
            // Named in an error by its header, or by its question when that
            // is all it has.
            label: if view.label.is_empty() {
                view.description.clone()
            } else {
                view.label.clone()
            },
            kind,
            write_in,
        });
        shown.push(view);
    }
    Ok((Form { fields, required }, shown))
}

/// One property as the field the reader sees, and how to check its answer.
fn field(id: &str, property: &Value) -> Result<(Field, Kind), String> {
    let object = property
        .as_object()
        .ok_or_else(|| format!("the form's field {id} is not an object"))?;
    let kind = property["type"].as_str().unwrap_or_default();
    let allowed: &[&str] = match kind {
        "string" => &[
            "enum",
            "enumNames",
            "oneOf",
            "minLength",
            "maxLength",
            "format",
            "default",
        ],
        "number" | "integer" => &["minimum", "maximum", "default"],
        "boolean" => &["default"],
        "array" => &["items", "minItems", "maxItems", "default"],
        _ => {
            return Err(format!(
                "the form's field {id} is of a kind cagents cannot show"
            ));
        }
    };
    if let Some(key) = object.keys().find(|key| {
        !matches!(key.as_str(), "type" | "title" | "description")
            && !allowed.contains(&key.as_str())
    }) {
        return Err(format!(
            "the form's field {id} says {key:?}, which cagents cannot check"
        ));
    }
    let count = |key: &str| -> Result<Option<u64>, String> {
        match property.get(key) {
            None => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("the form's field {id} has an unreadable {key}")),
        }
    };
    let bound = |key: &str| -> Result<Option<f64>, String> {
        match property.get(key) {
            None => Ok(None),
            Some(value) => value
                .as_f64()
                .map(Some)
                .ok_or_else(|| format!("the form's field {id} has an unreadable {key}")),
        }
    };
    let (choices, kind, multiple) = match kind {
        "string" if property.get("enum").is_some() || property.get("oneOf").is_some() => {
            let (choices, offers) = choices(id, property)?;
            (choices, Kind::One(offers), false)
        }
        "string" => (
            Vec::new(),
            Kind::Text {
                min: count("minLength")?,
                max: count("maxLength")?,
                format: match &property["format"] {
                    Value::Null => None,
                    format => Some(format.as_str().and_then(Format::read).ok_or_else(|| {
                        format!("the form's field {id} asks for a format cagents cannot check")
                    })?),
                },
            },
            false,
        ),
        "number" | "integer" => (
            Vec::new(),
            Kind::Number {
                integer: kind == "integer",
                min: bound("minimum")?,
                max: bound("maximum")?,
            },
            false,
        ),
        "boolean" => (
            vec![choice("true", "Yes"), choice("false", "No")],
            Kind::Boolean,
            false,
        ),
        _ => {
            let items = &property["items"];
            if items.as_object().is_none_or(|items| {
                items
                    .keys()
                    .any(|key| !matches!(key.as_str(), "type" | "enum" | "anyOf"))
            }) || items.get("type").is_some_and(|kind| kind != "string")
            {
                return Err(format!(
                    "the form's field {id} is a list of something other than choices"
                ));
            }
            let (choices, offers) = choices(id, items)?;
            (
                choices,
                Kind::Many {
                    choices: offers,
                    min: count("minItems")?,
                    max: count("maxItems")?,
                },
                true,
            )
        }
    };
    // The reader's choice is known by what it shows, so a choice field's
    // default is the choice the agent named; a list's defaults cannot be
    // shown as one initial answer.
    let initial = match (&kind, &property["default"]) {
        (_, Value::Null | Value::Array(_)) => String::new(),
        (Kind::One(offers), default) => offers
            .iter()
            .find(|offer| default.as_str() == Some(offer.value.as_str()))
            .map(|offer| offer.shown.clone())
            .unwrap_or_default(),
        (_, Value::String(text)) => text.clone(),
        (_, other) => other.to_string(),
    };
    let title = property["title"].as_str().unwrap_or_default();
    let explanation = property["description"].as_str().unwrap_or_default();
    // A field's label is a short header and its description the question
    // itself. A form field has a title and perhaps more words about it: the
    // title is what it asks, unless there is nothing more to say.
    let (label, description) = match (title, explanation) {
        ("", "") => (id.to_owned(), String::new()),
        (title, "") | ("", title) => (String::new(), title.to_owned()),
        (title, explanation) => (title.to_owned(), explanation.to_owned()),
    };
    Ok((
        Field {
            id: id.to_owned(),
            label,
            description,
            choices,
            multiple,
            secret: false,
            initial,
            choices_only: false,
        },
        kind,
    ))
}

/// The answers a one-of field or a list's items offer: a titled `oneOf` or
/// `anyOf` of constants, or an `enum`, perhaps with legacy `enumNames`.
fn choices(id: &str, schema: &Value) -> Result<(Vec<Choice>, Vec<Offer>), String> {
    let malformed = || format!("the form's field {id} has unreadable choices");
    if schema.get("enum").is_some()
        && (schema.get("oneOf").is_some() || schema.get("anyOf").is_some())
    {
        return Err(malformed());
    }
    let choices: Vec<Choice> = if let Some(values) = schema.get("enum") {
        let names = schema.get("enumNames").and_then(Value::as_array);
        values
            .as_array()
            .ok_or_else(malformed)?
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let value = value.as_str().ok_or_else(malformed)?;
                let name = names
                    .and_then(|names| names.get(index)?.as_str())
                    .unwrap_or(value);
                Ok(choice(value, name))
            })
            .collect::<Result<_, String>>()?
    } else {
        schema
            .get("oneOf")
            .or_else(|| schema.get("anyOf"))
            .and_then(Value::as_array)
            .ok_or_else(malformed)?
            .iter()
            .map(|option| {
                let value = option["const"].as_str().ok_or_else(malformed)?;
                if option
                    .as_object()
                    .is_some_and(|option| option.keys().any(|key| key != "const" && key != "title"))
                {
                    return Err(malformed());
                }
                Ok(choice(value, option["title"].as_str().unwrap_or(value)))
            })
            .collect::<Result<_, String>>()?
    };

    // An answer is read trimmed, so a value only blanks set apart cannot be
    // told from another, or chosen at all.
    if choices.is_empty()
        || choices.len() > MAX_CHOICES
        || choices.iter().any(|choice| choice.id.trim() != choice.id)
        || !distinct(choices.iter().map(|choice| choice.id.as_str()))
    {
        return Err(malformed());
    }
    // Known by its label where every label is its own, else by its value.
    let by_label = distinct(choices.iter().map(|choice| choice.label.trim()));
    Ok(choices
        .into_iter()
        .map(|mut choice| {
            let value = std::mem::take(&mut choice.id);
            choice.label = choice.label.trim().to_owned();
            choice.id = if by_label {
                choice.label.clone()
            } else {
                value.clone()
            };
            let offer = Offer {
                shown: choice.id.clone(),
                value,
            };
            (choice, offer)
        })
        .unzip())
}

/// Whether every name is given and none twice.
fn distinct<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    let mut seen = BTreeSet::new();
    names
        .into_iter()
        .all(|name| !name.is_empty() && seen.insert(name))
}

fn choice(id: &str, label: &str) -> Choice {
    Choice {
        id: id.to_owned(),
        label: label.to_owned(),
        description: String::new(),
    }
}

impl Form {
    /// The content to accept the form with, from the reader's answers: what
    /// they chose of a field's choices, and what they typed.
    pub fn content(&self, answers: &[Answer]) -> Result<Value, String> {
        let mut seen = BTreeSet::new();
        for answer in answers {
            if !self.fields.iter().any(|field| field.id == answer.field) {
                return Err("That answer is to a question this form does not ask.".into());
            }
            if !seen.insert(answer.field.as_str()) {
                return Err("A question was answered twice.".into());
            }
        }
        let mut content = Map::new();
        for field in &self.fields {
            let values: Vec<&str> = answers
                .iter()
                .find(|answer| answer.field == field.id)
                .into_iter()
                .flat_map(|answer| &answer.values)
                .filter(|value| !value.trim().is_empty())
                // Free text goes back as it was typed, and its length is what
                // the form's bounds measure.
                .map(|value| match field.kind {
                    Kind::Text { format: None, .. } => value.as_str(),
                    _ => value.trim(),
                })
                .collect();
            field.answer(&values, &mut content)?;
            if self.required.contains(&field.id) && !content.contains_key(&field.id) {
                // A list that may be empty is answered by choosing none of
                // it; anything else must be answered.
                if !matches!(field.kind, Kind::Many { min, .. } if min.unwrap_or(0) == 0) {
                    return Err(format!("Answer “{}” first.", field.label_or_id()));
                }
                content.insert(field.id.clone(), json!([]));
            }
        }
        Ok(Value::Object(content))
    }

    /// The questions and their answers in `content`, as the transcript
    /// keeps them once the form is gone.
    pub fn summary(&self, content: &Value, labels: &[Field]) -> String {
        let mut lines = Vec::new();
        for (field, shown) in self.fields.iter().zip(labels) {
            let offers: &[Offer] = match &field.kind {
                Kind::One(offers)
                | Kind::Many {
                    choices: offers, ..
                } => offers,
                _ => &[],
            };
            let label = |value: &str| {
                let id = offers
                    .iter()
                    .find(|offer| offer.value == value)
                    .map_or(value, |offer| offer.shown.as_str());
                shown
                    .choices
                    .iter()
                    .find(|choice| choice.id == id)
                    .map_or(id, |choice| choice.label.as_str())
                    .to_owned()
            };
            let mut answered: Vec<String> = match &content[&field.id] {
                Value::Null => Vec::new(),
                Value::String(id) => vec![label(id)],
                Value::Array(ids) => ids.iter().filter_map(Value::as_str).map(label).collect(),
                Value::Bool(yes) => vec![if *yes { "Yes" } else { "No" }.to_owned()],
                other => vec![other.to_string()],
            };
            if let Some(typed) = field
                .write_in
                .as_ref()
                .and_then(|write_in| content[write_in].as_str())
            {
                answered.push(typed.to_owned());
            }
            lines.push((
                shown,
                if answered.is_empty() {
                    "Not answered".to_owned()
                } else {
                    format!("Answered: {}", answered.join(", "))
                },
            ));
        }
        record(lines)
    }
}

/// What the reader was asked in `field`: its question, or its label when
/// that is all it has.
fn question(field: &Field) -> &str {
    if field.description.is_empty() {
        &field.label
    } else {
        &field.description
    }
}

/// The record of a form the transcript keeps once its card is gone: each
/// question, then on its own line what became of it.
fn record<'a>(outcomes: impl IntoIterator<Item = (&'a Field, String)>) -> String {
    outcomes
        .into_iter()
        .map(|(field, outcome)| format!("{}\n{outcome}", question(field)))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The record of `fields` none of which was answered, saying `why`. A form
/// with nothing shown to answer is only `why`.
pub(super) fn unanswered(fields: &[Field], why: &str) -> String {
    if fields.is_empty() {
        return why.to_owned();
    }
    record(fields.iter().map(|field| (field, why.to_owned())))
}

/// The values of the choices among `values`, each once, in the order the
/// reader gave them: a choice also typed out is still one answer.
fn chosen<'a>(values: &[&str], choices: &'a [Offer]) -> Vec<&'a str> {
    let mut chosen = Vec::new();
    for value in values {
        if let Some(offer) = choices.iter().find(|offer| offer.shown == *value)
            && !chosen.contains(&offer.value.as_str())
        {
            chosen.push(offer.value.as_str());
        }
    }
    chosen
}

impl FormField {
    fn label_or_id(&self) -> &str {
        if self.label.is_empty() {
            &self.id
        } else {
            &self.label
        }
    }

    /// Puts what the reader gave for this field into `content`. Nothing
    /// given leaves the field out, which only a required one refuses.
    fn answer(&self, values: &[&str], content: &mut Map<String, Value>) -> Result<(), String> {
        let name = self.label_or_id();
        let typed = |values: &[&str], choices: &[Offer]| -> Result<Option<String>, String> {
            let typed: Vec<&str> = values
                .iter()
                .copied()
                .filter(|value| !choices.iter().any(|offer| offer.shown == *value))
                .collect();
            match (typed.as_slice(), &self.write_in) {
                ([], _) => Ok(None),
                ([text], Some(_)) => Ok(Some((*text).to_owned())),
                (_, Some(_)) => Err(format!("Type one answer to “{name}”.")),
                (_, None) => Err(format!("Choose one of the answers to “{name}”.")),
            }
        };
        match &self.kind {
            Kind::Text { min, max, format } => match values {
                [] => {}
                [text] => {
                    let length = text.chars().count() as u64;
                    if min.is_some_and(|min| length < min) || max.is_some_and(|max| length > max) {
                        return Err(format!(
                            "The answer to “{name}” must be {} characters.",
                            match (min, max) {
                                (Some(min), Some(max)) => format!("{min} to {max}"),
                                (Some(min), None) => format!("at least {min}"),
                                (None, Some(max)) => format!("at most {max}"),
                                (None, None) => unreachable!(),
                            }
                        ));
                    }
                    if let Some(format) = format.filter(|format| !format.accepts(text)) {
                        return Err(format!("The answer to “{name}” must be {}.", format.noun()));
                    }
                    content.insert(self.id.clone(), json!(text));
                }
                _ => return Err(format!("Give one answer to “{name}”.")),
            },
            Kind::Number { integer, min, max } => match values {
                [] => {}
                [text] => {
                    let number = text
                        .parse::<f64>()
                        .ok()
                        .filter(|number| number.is_finite())
                        .filter(|number| !integer || number.fract() == 0.0)
                        .ok_or_else(|| {
                            format!(
                                "The answer to “{name}” must be {}.",
                                if *integer {
                                    "a whole number"
                                } else {
                                    "a number"
                                }
                            )
                        })?;
                    // Past 2^53 a whole number is no longer exact.
                    if min.is_some_and(|min| number < min)
                        || max.is_some_and(|max| number > max)
                        || (*integer && number.abs() > 9_007_199_254_740_992.0)
                    {
                        return Err(format!("The answer to “{name}” is out of range."));
                    }
                    content.insert(
                        self.id.clone(),
                        if *integer {
                            json!(number as i64)
                        } else {
                            json!(number)
                        },
                    );
                }
                _ => return Err(format!("Give one answer to “{name}”.")),
            },
            Kind::Boolean => match values {
                [] => {}
                ["true"] => {
                    content.insert(self.id.clone(), json!(true));
                }
                ["false"] => {
                    content.insert(self.id.clone(), json!(false));
                }
                _ => return Err(format!("Answer “{name}” with Yes or No.")),
            },
            Kind::One(choices) => {
                let chosen = chosen(values, choices);
                let typed = typed(values, choices)?;
                match chosen.as_slice() {
                    [] => {}
                    [one] => {
                        content.insert(self.id.clone(), json!(one));
                    }
                    _ => return Err(format!("Choose one answer to “{name}”.")),
                }
                if let (Some(text), Some(write_in)) = (typed, &self.write_in) {
                    content.insert(write_in.clone(), json!(text));
                }
            }
            Kind::Many { choices, min, max } => {
                let chosen = chosen(values, choices);
                let typed = typed(values, choices)?;
                let count = chosen.len() as u64;
                if count > 0 || typed.is_none() {
                    if count > 0
                        && (min.is_some_and(|min| count < min)
                            || max.is_some_and(|max| count > max))
                    {
                        return Err(format!(
                            "Choose {} of the answers to “{name}”.",
                            match (min, max) {
                                (Some(min), Some(max)) if min == max => format!("{min}"),
                                (Some(min), Some(max)) => format!("{min} to {max}"),
                                (Some(min), None) => format!("at least {min}"),
                                (None, Some(max)) => format!("at most {max}"),
                                (None, None) => unreachable!(),
                            }
                        ));
                    }
                    if count > 0 {
                        content.insert(self.id.clone(), json!(chosen));
                    }
                }
                if let (Some(text), Some(write_in)) = (typed, &self.write_in) {
                    content.insert(write_in.clone(), json!(text));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Antigravity 1.5.20 asked for two `ask_question` questions, as
    /// recorded.
    fn antigravity() -> Value {
        json!({"type": "object", "properties": {
            "q1": {"type": "string", "title": "Which color should the logo use?",
                   "oneOf": [{"const": "1", "title": "(Recommended) green"},
                             {"const": "2", "title": "red"},
                             {"const": "3", "title": "blue"}]},
            "q1_other": {"type": "string", "title": "Other",
                         "description": "Optional free-form answer to: Which color should the logo use?"},
            "q2": {"type": "array", "title": "Which platforms to target?",
                   "items": {"anyOf": [{"const": "1", "title": "linux"},
                                       {"const": "2", "title": "mac"},
                                       {"const": "3", "title": "windows"}]}},
            "q2_other": {"type": "string", "title": "Other",
                         "description": "Optional free-form answer to: Which platforms to target?"}}})
    }

    fn answer(field: &str, values: &[&str]) -> Answer {
        Answer {
            field: field.into(),
            values: values.iter().map(|value| (*value).into()).collect(),
        }
    }

    #[test]
    fn free_text_goes_back_as_it_was_typed() {
        let schema = json!({"type": "object", "required": ["text", "mail"], "properties": {
            "text": {"type": "string", "maxLength": 4},
            "mail": {"type": "string", "format": "email"},
        }});
        let (form, _) = form(&schema, Dialect::Mcp).unwrap();
        let answers = |text| [answer("text", &[text]), answer("mail", &[" a@b.example "])];
        assert_eq!(
            form.content(&answers("  a\n")).unwrap(),
            json!({"text": "  a\n", "mail": "a@b.example"})
        );
        assert!(form.content(&answers("  abc")).is_err(), "five characters");
        assert!(form.content(&answers("   ")).is_err(), "blank is no answer");
    }

    #[test]
    fn only_antigravity_s_count_of_its_questions_goes_unsaid() {
        for message in ["The agent has a question.", "The agent has 2 questions."] {
            assert!(counts_questions(message), "{message}");
        }
        for message in [
            "The agent has questions.",
            "The agent has 2 questions about the deploy.",
            "Choose where the build goes.",
            "",
        ] {
            assert!(!counts_questions(message), "{message}");
        }
    }

    #[test]
    fn antigravity_questions_are_choices_with_their_own_typed_answer() {
        let (_, fields) = form(&antigravity(), Dialect::Acp).unwrap();
        assert_eq!(fields.len(), 2, "a write-in is not a question of its own");
        assert_eq!(fields[0].id, "q1");
        assert_eq!(fields[0].description, "Which color should the logo use?");
        assert!(fields[0].label.is_empty());
        assert!(!fields[0].multiple);
        assert_eq!(
            fields[0]
                .choices
                .iter()
                .map(|choice| (choice.id.as_str(), choice.label.as_str()))
                .collect::<Vec<_>>(),
            [
                ("(Recommended) green", "(Recommended) green"),
                ("red", "red"),
                ("blue", "blue")
            ]
        );
        assert_eq!(fields[1].description, "Which platforms to target?");
        assert!(fields[1].multiple);
        assert_eq!(fields[1].choices.len(), 3);
        assert!(
            fields.iter().all(|field| !field.choices_only),
            "each question takes a typed answer as well"
        );
    }

    #[test]
    fn choices_and_typed_answers_go_back_as_the_agent_named_them() {
        let (form, fields) = form(&antigravity(), Dialect::Acp).unwrap();
        let content = form
            .content(&[
                answer("q1", &["(Recommended) green"]),
                answer("q2", &["linux", "mac"]),
            ])
            .unwrap();
        assert_eq!(content, json!({"q1": "1", "q2": ["1", "2"]}));
        assert_eq!(
            form.summary(&content, &fields),
            "Which color should the logo use?\nAnswered: (Recommended) green\n\nWhich platforms to target?\nAnswered: linux, mac"
        );
        // A typed answer in place of a choice, as recorded with 1.5.20.
        let content = form
            .content(&[
                answer("q1", &[" purple "]),
                answer("q2", &["windows", "bsd"]),
            ])
            .unwrap();
        assert_eq!(
            content,
            json!({"q1_other": "purple", "q2": ["3"], "q2_other": "bsd"})
        );
        // A typed "2" is the reader's own answer, not the agent's choice 2.
        assert_eq!(
            form.content(&[answer("q1", &["2"]), answer("q2", &["1"])])
                .unwrap(),
            json!({"q1_other": "2", "q2_other": "1"})
        );
        // Nothing answered leaves the question out; nothing is required.
        let content = form
            .content(&[answer("q1", &[]), answer("q2", &[""])])
            .unwrap();
        assert_eq!(content, json!({}));
        assert_eq!(
            form.summary(&content, &fields),
            "Which color should the logo use?\nNot answered\n\nWhich platforms to target?\nNot answered"
        );
    }

    #[test]
    fn answers_the_form_cannot_take_are_refused() {
        let (form, _) = form(&antigravity(), Dialect::Acp).unwrap();
        for answers in [
            vec![answer("q1", &["red", "blue"])],
            vec![answer("q1", &["purple", "violet"])],
            vec![answer("q1_other", &["purple"])],
            vec![answer("q3", &["1"])],
            vec![answer("q1", &["red"]), answer("q1", &["blue"])],
        ] {
            assert!(form.content(&answers).is_err(), "{answers:?}");
        }
    }

    #[test]
    fn plain_mcp_fields_are_typed_checked_and_required() {
        let schema = json!({"type": "object", "required": ["name", "count"], "properties": {
            "name": {"type": "string", "title": "Name", "description": "Who to greet",
                     "minLength": 2, "maxLength": 8},
            "count": {"type": "integer", "title": "How many?", "minimum": 1, "maximum": 3},
            "ratio": {"type": "number"},
            "loud": {"type": "boolean", "title": "Shout?", "default": false},
            "tone": {"type": "string", "enum": ["warm", "dry"], "enumNames": ["Warm", "Dry"],
                     "default": "dry"},
            "tone_other": {"type": "string", "minLength": 1}}});
        let (form, fields) = form(&schema, Dialect::Acp).unwrap();
        let by_id = |id: &str| fields.iter().find(|field| field.id == id).unwrap();
        assert_eq!(
            (
                by_id("name").label.as_str(),
                by_id("name").description.as_str()
            ),
            ("Name", "Who to greet")
        );
        assert_eq!(by_id("count").description, "How many?");
        assert_eq!(by_id("ratio").label, "ratio");
        assert_eq!(by_id("loud").initial, "false");
        assert_eq!(by_id("tone").choices[1].label, "Dry");
        // A default choice starts chosen, known as the reader sees it.
        assert_eq!(by_id("tone").initial, "Dry");
        // Choices with no companion to type into take only themselves.
        assert!(by_id("tone").choices_only && by_id("loud").choices_only);
        assert!(!by_id("name").choices_only && !by_id("tone_other").choices_only);
        // A companion with rules of its own stays a field of its own.
        assert!(fields.iter().any(|field| field.id == "tone_other"));
        let content = form
            .content(&[
                answer("name", &["Ada"]),
                answer("count", &["2"]),
                answer("ratio", &["0.5"]),
                answer("loud", &["true"]),
                answer("tone", &["Dry"]),
            ])
            .unwrap();
        assert_eq!(
            content,
            json!({"name": "Ada", "count": 2, "ratio": 0.5, "loud": true, "tone": "dry"})
        );
        for answers in [
            vec![answer("count", &["2"])],
            vec![answer("name", &["A"]), answer("count", &["2"])],
            vec![answer("name", &["Ada"]), answer("count", &["2.5"])],
            vec![answer("name", &["Ada"]), answer("count", &["9"])],
            vec![
                answer("name", &["Ada"]),
                answer("count", &["2"]),
                answer("loud", &["maybe"]),
            ],
            vec![
                answer("name", &["Ada"]),
                answer("count", &["2"]),
                answer("tone", &["sweet"]),
            ],
        ] {
            assert!(form.content(&answers).is_err(), "{answers:?}");
        }
    }

    #[test]
    fn a_form_with_rules_cagents_cannot_check_is_refused_whole() {
        for schema in [
            json!({"type": "object", "properties": {"host": {"type": "string", "format": "hostname"}}}),
            json!({"type": "object", "properties": {"x": {"type": "object"}}}),
            json!({"type": "object", "properties": {"x": {"type": "string", "pattern": "a+"}}}),
            json!({"type": "object", "properties": {"x": {"type": "array", "items": {"type": "number"}}}}),
            json!({"type": "object", "properties": {"x": {"type": "string", "enum": [1, 2]}}}),
            json!({"type": "object", "properties": {"x": {"type": "string", "enum": ["a", "a"]}}}),
            json!({"type": "object", "properties": {"x": {"type": "string", "enum": ["a", " b"]}}}),
            json!({"type": "object", "properties": {"x": {"type": "string", "enum": ["a"],
                   "oneOf": [{"const": "b"}]}}}),
            json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": ["y"]}),
            json!({"type": "object", "properties": {"x": {"type": "string"}},
                   "additionalProperties": false, "allOf": []}),
            json!({"type": "array"}),
        ] {
            assert!(form(&schema, Dialect::Acp).is_err(), "{schema}");
        }
    }

    #[test]
    fn a_form_without_fields_only_asks_to_go_ahead() {
        for schema in [
            json!({"type": "object", "properties": {}}),
            json!({"type": "object"}),
        ] {
            let (form, fields) = form(&schema, Dialect::Mcp).unwrap();
            assert!(fields.is_empty(), "{schema}");
            assert_eq!(form.content(&[]).unwrap(), json!({}));
            assert!(form.content(&[answer("x", &["1"])]).is_err());
        }
    }

    #[test]
    fn only_an_acp_agent_s_other_property_is_a_typed_answer() {
        let (form, fields) = form(&antigravity(), Dialect::Mcp).unwrap();
        assert_eq!(
            fields
                .iter()
                .map(|field| field.id.as_str())
                .collect::<Vec<_>>(),
            ["q1", "q1_other", "q2", "q2_other"]
        );
        assert!(fields[0].choices_only && fields[2].choices_only);
        assert!(form.content(&[answer("q1", &["purple"])]).is_err());
        assert_eq!(
            form.content(&[answer("q1_other", &["purple"])]).unwrap(),
            json!({"q1_other": "purple"})
        );
    }

    #[test]
    fn an_error_names_the_field_as_the_reader_sees_it() {
        let schema = json!({"type": "object", "required": ["a", "b", "c"], "properties": {
            "a": {"type": "string", "title": "Name", "description": "Who to greet"},
            "b": {"type": "string", "title": "Where to?"},
            "c": {"type": "string"}}});
        let (form, _) = form(&schema, Dialect::Mcp).unwrap();
        let fill = |a: &[&str], b: &[&str]| [answer("a", a), answer("b", b)];
        assert_eq!(
            form.content(&fill(&[], &[])).unwrap_err(),
            "Answer “Name” first."
        );
        assert_eq!(
            form.content(&fill(&["Ada"], &[])).unwrap_err(),
            "Answer “Where to?” first."
        );
        assert_eq!(
            form.content(&fill(&["Ada"], &["Home"])).unwrap_err(),
            "Answer “c” first."
        );
    }

    #[test]
    fn a_yes_or_no_default_starts_chosen_and_is_recorded_as_said() {
        let schema = json!({"type": "object", "properties": {
            "loud": {"type": "boolean", "title": "Shout?", "default": true}}});
        let (form, fields) = form(&schema, Dialect::Mcp).unwrap();
        assert_eq!(fields[0].initial, "true");
        assert!(fields[0].choices.iter().any(|choice| choice.id == "true"));
        let content = form.content(&[answer("loud", &["true"])]).unwrap();
        assert_eq!(content, json!({"loud": true}));
        assert_eq!(form.summary(&content, &fields), "Shout?\nAnswered: Yes");
    }

    #[test]
    fn a_list_respects_how_many_may_be_chosen() {
        let schema = json!({"type": "object", "properties": {
            "pick": {"type": "array", "minItems": 1, "maxItems": 2,
                     "items": {"type": "string", "enum": ["a", "b", "c"]}}}});
        let (form, _) = form(&schema, Dialect::Acp).unwrap();
        assert_eq!(
            form.content(&[answer("pick", &["a", "c"])]).unwrap(),
            json!({"pick": ["a", "c"]})
        );
        assert!(form.content(&[answer("pick", &["a", "b", "c"])]).is_err());
        assert_eq!(form.content(&[]).unwrap(), json!({}));
        // A list the form requires may be answered by choosing none of it,
        // unless it says how many to choose.
        let required = |min: u64| {
            json!({"type": "object", "required": ["pick"], "properties": {
                "pick": {"type": "array", "minItems": min,
                         "items": {"type": "string", "enum": ["a", "b"]}}}})
        };
        let (none, _) = super::form(&required(0), Dialect::Acp).unwrap();
        assert_eq!(none.content(&[]).unwrap(), json!({"pick": []}));
        let (some, _) = super::form(&required(1), Dialect::Acp).unwrap();
        assert!(some.content(&[]).is_err());
        // A choice also typed out is still one answer.
        assert_eq!(
            form.content(&[answer("pick", &["b", "b"])]).unwrap(),
            json!({"pick": ["b"]})
        );
    }

    #[test]
    fn formatted_text_is_checked_as_the_agent_would() {
        let schema = json!({"type": "object", "properties": {
            "email": {"type": "string", "format": "email"},
            "site": {"type": "string", "format": "uri"},
            "day": {"type": "string", "format": "date"},
            "at": {"type": "string", "format": "date-time"}}});
        let (form, _) = form(&schema, Dialect::Acp).unwrap();
        let answers = |email: &str, site: &str, day: &str, at: &str| {
            [
                answer("email", &[email]),
                answer("site", &[site]),
                answer("day", &[day]),
                answer("at", &[at]),
            ]
        };
        assert_eq!(
            form.content(&answers(
                "ada@example.com",
                "https://example.com/a",
                "2026-03-31",
                "2026-03-31T09:30:00Z"
            ))
            .unwrap(),
            json!({"email": "ada@example.com", "site": "https://example.com/a",
                   "day": "2026-03-31", "at": "2026-03-31T09:30:00Z"})
        );
        for wrong in [
            answers(
                "ada",
                "https://example.com",
                "2026-03-31",
                "2026-03-31T09:30:00Z",
            ),
            answers(
                "ada@example.com",
                "example dot com",
                "2026-03-31",
                "2026-03-31T09:30:00Z",
            ),
            answers(
                "ada@example.com",
                "https://example.com",
                "2026-02-30",
                "2026-03-31T09:30:00Z",
            ),
            answers(
                "ada@example.com",
                "https://example.com",
                "2026-03-31",
                "2026-03-31 09:30",
            ),
        ] {
            let error = form.content(&wrong).unwrap_err();
            assert!(error.contains("must be"), "{error}");
        }
    }
}
