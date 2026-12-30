//! Identifiers the shared library and the crates split out of it name: random
//! ids for durable records, and opaque evidence strings such as a boot id.
//!
//! It names nothing else in cagents, so a crate beneath the shared library can
//! carry these ids without depending on it.

use std::{
    fmt,
    hash::{Hash, Hasher},
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

macro_rules! id_type {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        /// The second half of an id tells it from others as well as all 16
        /// bytes would: it is random, or a hash of all that the id was made
        /// from. Looking an id up in a map this way takes a third less.
        impl Hash for $name {
            fn hash<H: Hasher>(&self, state: &mut H) {
                let (_, second) = self.0.as_u64_pair();
                state.write_u64(second);
            }
        }

        impl $name {
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }

            pub const fn from_uuid(id: Uuid) -> Self {
                Self(id)
            }

            pub const fn as_uuid(self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(value).map(Self)
            }
        }

        impl From<Uuid> for $name {
            fn from(value: Uuid) -> Self {
                Self(value)
            }
        }

        impl From<$name> for Uuid {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

id_type!(WorkspaceId);
id_type!(CardId);
id_type!(ProjectId);
id_type!(WorktreeId);
id_type!(ChannelId);
id_type!(TerminalId);
id_type!(BrowserId);
id_type!(OperationId);
id_type!(AgentId);
id_type!(RunId);
id_type!(MessageId);

/// The fewest characters of an ID that name it, so a short word or number that
/// names nothing isn't taken for the start of some unrelated ID. Listings
/// print eight or more.
pub const MIN_ID_PREFIX: usize = 4;

/// `handle` as the lower-case start of an ID, or a whole one: at least
/// [`MIN_ID_PREFIX`] characters, each a hexadecimal digit or a hyphen where an
/// ID has it. `None` for anything else, which no command may match to an ID.
pub fn id_prefix(handle: &str) -> Option<String> {
    const WHOLE: &str = "00000000-0000-0000-0000-000000000000";
    let prefix = handle.to_ascii_lowercase();
    let fits = (MIN_ID_PREFIX..=WHOLE.len()).contains(&prefix.len())
        && prefix.bytes().zip(WHOLE.bytes()).all(|(given, place)| {
            if place == b'-' {
                given == b'-'
            } else {
                given.is_ascii_hexdigit()
            }
        });
    fits.then_some(prefix)
}

macro_rules! evidence_type {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_inner(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }
    };
}

evidence_type!(BootId);
evidence_type!(HostSessionId);
evidence_type!(HostIncarnation);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_four_or_more_characters_of_an_id_are_the_start_of_one() {
        let whole = "1a2b3c4d-0000-4000-8000-000000000001";
        for given in ["1a2b", "1a2b3c4d", "1a2b3c4d-", "1a2b3c4d-00", whole] {
            assert_eq!(id_prefix(given).as_deref(), Some(given));
        }
        assert_eq!(id_prefix("1A2B3").as_deref(), Some("1a2b3"));
        let longer = format!("{whole}0");
        for given in [
            "",
            "7",
            "fe",
            "1a2",
            "#1234",
            "work",
            "1a2b-3c4d",
            "1a2b3c4d0",
            " 1a2b",
            &longer,
        ] {
            assert_eq!(id_prefix(given), None, "{given:?}");
        }
    }
}
