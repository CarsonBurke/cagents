//! How a command names a bot.
use uuid::Uuid;

/// A bot as a person types it: its whole ID, or its name or the start of its
/// ID, which only the bots there are can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotRef {
    Id(Uuid),
    Named(String),
}

impl std::str::FromStr for BotRef {
    type Err = &'static str;

    fn from_str(typed: &str) -> Result<Self, Self::Err> {
        let typed = typed.trim();
        if typed.is_empty() {
            return Err("name a bot, by its name or its ID");
        }
        Ok(Uuid::parse_str(typed).map_or_else(|_| Self::Named(typed.to_owned()), Self::Id))
    }
}
