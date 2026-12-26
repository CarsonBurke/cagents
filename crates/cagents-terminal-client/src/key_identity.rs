use cagents::terminal::{KeyInput, TerminalKey};

/// What makes a press and a release those of one key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyIdentity(TerminalKey, Option<char>);

impl From<&KeyInput> for KeyIdentity {
    fn from(input: &KeyInput) -> Self {
        let key = match input.key {
            TerminalKey::Character(value) => {
                TerminalKey::Character(input.unshifted_codepoint.unwrap_or(value))
            }
            key => key,
        };
        Self(key, input.unshifted_codepoint)
    }
}
