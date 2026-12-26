//! What a person has answered to one field of an agent's question: the options
//! they chose, apart from their own words. Words can read just like an
//! option, whole or on the way to something longer, and are still words.

use super::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FieldValue {
    /// The IDs of the options chosen, in the order they were.
    pub(super) chosen: Vec<String>,
    /// What the box beside the options holds.
    pub(super) typed: String,
}

/// Whether `field` has a box to type an answer in. One that takes one of its
/// options and nothing else has none: it would only collect an answer the
/// agent refuses.
pub(super) fn takes_typed(field: &chat::Field) -> bool {
    !field.choices_only || field.choices.is_empty()
}

pub(super) fn offers(field: &chat::Field, choice: &str) -> bool {
    field.choices.iter().any(|offered| offered.id == choice)
}

impl FieldValue {
    /// The answer a field starts with.
    pub(super) fn initial(field: &chat::Field) -> Self {
        let preset = field.initial.clone();
        if offers(field, &preset) && !preset.is_empty() {
            Self {
                chosen: vec![preset],
                typed: String::new(),
            }
        } else if field.choices_only {
            // A preset a choices-only field would refuse is not shown as an
            // answer the reader could not have given.
            Self::default()
        } else {
            Self {
                chosen: Vec::new(),
                typed: preset,
            }
        }
    }

    /// Chooses `choice`: one of many is taken back by choosing it again, and
    /// one of a single answer's replaces whatever was there.
    pub(super) fn choose(&mut self, field: &chat::Field, choice: String) {
        if field.multiple {
            if let Some(index) = self.chosen.iter().position(|chosen| *chosen == choice) {
                self.chosen.remove(index);
            } else {
                self.chosen.push(choice);
            }
        } else if field.choices_only && self.chosen == [choice.as_str()] {
            // With no box to empty, choosing the answer again is how the
            // reader takes it back.
            self.chosen.clear();
        } else {
            self.chosen = vec![choice];
            self.typed.clear();
        }
    }

    /// The box now holds `text`, which a single answer has in place of an
    /// option and several have beside them.
    pub(super) fn write(&mut self, field: &chat::Field, text: String) {
        if !field.multiple {
            self.chosen.clear();
        }
        self.typed = text;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.chosen.is_empty() && self.typed.is_empty()
    }

    /// The values sent. An option `field` no longer offers isn't on the card,
    /// so it isn't sent either, and one also typed out is one answer.
    pub(super) fn sent(&self, field: &chat::Field) -> Vec<String> {
        let mut values: Vec<String> = self
            .chosen
            .iter()
            .filter(|choice| offers(field, choice))
            .cloned()
            .collect();
        if !self.typed.is_empty() && !values.contains(&self.typed) {
            values.push(self.typed.clone());
        }
        values
    }

    /// The values as they are saved, and which of them was typed.
    pub(super) fn saved(&self) -> (Vec<String>, Option<usize>) {
        let mut values = self.chosen.clone();
        let typed = (!self.typed.is_empty()).then_some(values.len());
        if typed.is_some() {
            values.push(self.typed.clone());
        }
        (values, typed)
    }

    /// What was [saved](Self::saved) for `field`. Older versions didn't
    /// always save which value was typed, and the options may have changed
    /// since: words that are no option were typed.
    pub(super) fn restored(
        field: &chat::Field,
        mut values: Vec<String>,
        typed: Option<usize>,
    ) -> Self {
        let typed = typed
            .filter(|at| *at < values.len() && takes_typed(field))
            .or_else(|| values.iter().position(|value| !offers(field, value)))
            .map(|at| values.remove(at))
            .unwrap_or_default();
        values.retain(|value| offers(field, value));
        Self {
            chosen: values,
            typed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(choices: &[&str], multiple: bool) -> chat::Field {
        chat::Field {
            id: "go".into(),
            label: "Go".into(),
            description: "Shall I go on?".into(),
            choices: choices
                .iter()
                .map(|id| chat::Choice {
                    id: (*id).into(),
                    label: (*id).into(),
                    description: String::new(),
                })
                .collect(),
            multiple,
            secret: false,
            initial: String::new(),
            choices_only: false,
        }
    }

    #[test]
    fn words_that_read_like_an_option_choose_none() {
        // "No" begins "Not yet", and both are offered. Each text is what the
        // box holds after a key, a paste or a deletion.
        for multiple in [false, true] {
            let field = field(&["No", "Not yet"], multiple);
            let mut value = FieldValue::default();
            for text in ["N", "No", "Not", "Not yet", "Not yet, no", "Not yet", "No"] {
                value.write(&field, text.into());
                assert_eq!(value.typed, text);
                assert!(value.chosen.is_empty(), "{text}, several: {multiple}");
                assert_eq!(value.sent(&field), [text]);
            }
            value.write(&field, String::new());
            assert!(value.is_empty());
        }
    }

    #[test]
    fn a_single_answer_is_the_last_thing_chosen_or_typed() {
        let field = field(&["Yes", "No"], false);
        let mut value = FieldValue::default();
        value.write(&field, "No, wait".into());
        value.choose(&field, "Yes".into());
        assert_eq!(value.sent(&field), ["Yes"]);
        assert_eq!(value.typed, "", "the box is empty again");
        value.write(&field, "No".into());
        assert!(value.chosen.is_empty());
        assert_eq!(value.sent(&field), ["No"]);
    }

    #[test]
    fn several_answers_keep_what_is_typed_beside_what_is_chosen() {
        let field = field(&["Yes", "No"], true);
        let mut value = FieldValue::default();
        value.write(&field, "No".into());
        value.choose(&field, "Yes".into());
        assert_eq!(value.sent(&field), ["Yes", "No"]);
        value.write(&field, "Not now".into());
        assert_eq!(value.sent(&field), ["Yes", "Not now"]);

        // An option both chosen and typed out is one answer, and taking the
        // choice back leaves the words.
        value.choose(&field, "Yes".into());
        value.write(&field, "No".into());
        value.choose(&field, "No".into());
        assert_eq!(value.sent(&field), ["No"]);
        value.choose(&field, "No".into());
        assert!(value.chosen.is_empty());
        assert_eq!(value.typed, "No");
    }

    #[test]
    fn a_saved_answer_comes_back_as_it_was_given() {
        let field = field(&["Yes", "No"], true);
        for (chosen, typed) in [
            (vec![], "No"),
            (vec!["No"], ""),
            (vec!["No"], "No"),
            (vec!["No", "Yes"], "Not now"),
        ] {
            let value = FieldValue {
                chosen: chosen.into_iter().map(String::from).collect(),
                typed: typed.into(),
            };
            let (values, at) = value.saved();
            assert_eq!(FieldValue::restored(&field, values, at), value);
        }
    }

    #[test]
    fn an_answer_an_older_version_saved_loses_no_words() {
        let mut field = field(&["Yes", "No"], true);
        let restored = |field: &chat::Field, values: &[&str], typed| {
            let values = values.iter().map(|value| (*value).to_owned()).collect();
            let value = FieldValue::restored(field, values, typed);
            (value.chosen, value.typed)
        };
        let yes = || vec!["Yes".to_owned()];
        // The words may come first, and may not be marked.
        for typed in [Some(0), None, Some(7)] {
            let value = restored(&field, &["Not now", "Yes"], typed);
            assert_eq!(value, (yes(), "Not now".into()), "{typed:?}");
        }
        assert_eq!(restored(&field, &["Yes"], None), (yes(), String::new()));
        // An option that is gone is only words now.
        assert_eq!(restored(&field, &["Maybe"], None), (vec![], "Maybe".into()));
        // Without a box, nothing is put where it can't be seen.
        field.choices_only = true;
        assert_eq!(restored(&field, &["Yes"], Some(0)), (yes(), String::new()));
    }
}
