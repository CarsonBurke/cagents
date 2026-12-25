//! How a command line names something whose ID a listing prints.

use std::{convert::Infallible, str::FromStr};

/// A whole ID, or something else that may name one: the start of an ID, or a
/// name. What it names is looked up where the listing is at hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handle<T> {
    Id(T),
    Named(String),
}

impl<T: FromStr> FromStr for Handle<T> {
    type Err = Infallible;

    fn from_str(text: &str) -> Result<Self, Infallible> {
        let text = text.trim();
        Ok(text
            .parse()
            .map_or_else(|_| Self::Named(text.to_owned()), Self::Id))
    }
}

/// Whether `text` can be the start of an ID: as many characters as commands
/// ask of one, and nothing an ID lacks.
pub fn starts_an_id(text: &str) -> bool {
    text.len() >= 4 && text.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}
