//! Bots by what a person calls them: a name, or the start of an ID.
use super::*;
use cagents::automations::{BotRef, Summary};

/// The fewest characters of an ID that name a bot, as they do a chat.
const MIN_ID_PREFIX: usize = 4;

/// The bots a command names, looked up once for all of them, and only where
/// one isn't a whole ID.
pub(super) struct Bots<'a> {
    context: &'a ServiceRequestContext,
    known: Option<Vec<Summary>>,
}

impl<'a> Bots<'a> {
    pub fn new(context: &'a ServiceRequestContext) -> Self {
        Self {
            context,
            known: None,
        }
    }

    pub fn id(&mut self, bot: BotRef) -> Result<Uuid, AppError> {
        let typed = match bot {
            BotRef::Id(id) => return Ok(id),
            BotRef::Named(typed) => typed,
        };
        let known = match self.known.take() {
            Some(known) => known,
            None => share::all(&mut share::Connection::open(self.context)?)?,
        };
        find(
            self.known.insert(known),
            &typed,
            &super::super::format::program(),
            self.context.hosted_agent(),
        )
    }

    pub fn optional(&mut self, bot: Option<BotRef>) -> Result<Option<Uuid>, AppError> {
        bot.map(|bot| self.id(bot)).transpose()
    }
}

/// The bot called `typed`, whatever its case, or else the one whose ID starts
/// so. Several are refused, naming each with an ID that is its alone. An agent
/// that is `hosted` here sees its own project's bots.
fn find(known: &[Summary], typed: &str, program: &str, hosted: bool) -> Result<Uuid, AppError> {
    let called = typed.to_lowercase();
    let mut found: Vec<&Summary> = known
        .iter()
        .filter(|bot| bot.name.trim().to_lowercase() == called)
        .collect();
    if found.is_empty() && typed.len() >= MIN_ID_PREFIX {
        found = known
            .iter()
            .filter(|bot| bot.id.to_string().starts_with(&called))
            .collect();
    }
    let shown = super::super::format::visible(typed);
    match found.as_slice() {
        [bot] => Ok(bot.id),
        [] => Err(AppError::new(
            "not_found",
            format!(
                "No bot{} has the name or ID \"{shown}\"; `{program} bot list` lists them. A bot that was removed goes by its whole ID",
                if hosted { " in this project" } else { "" }
            ),
        )),
        several => {
            let ids: Vec<String> = several.iter().map(|bot| bot.id.to_string()).collect();
            let length = super::super::format::abbreviation(ids.iter().map(String::as_str));
            let mut message =
                format!("\"{shown}\" names more than one bot. Name one of these by its ID:");
            for (bot, id) in several.iter().zip(&ids) {
                message.push_str(&format!(
                    "\n  {}  {}  {}",
                    super::super::format::prefix(id, length),
                    hidden_text::shown_line(&bot.name),
                    super::super::format::plain(&bot.directory.to_string_lossy()),
                ));
            }
            Err(AppError {
                kind: "ambiguous",
                message,
                details: Some(json!({
                    "bots": several
                        .iter()
                        .map(|bot| json!({"id": bot.id, "name": bot.name}))
                        .collect::<Vec<_>>(),
                })),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot(id: &str, name: &str) -> Summary {
        Summary {
            id: id.parse().unwrap(),
            name: name.into(),
            ..super::super::tests::summary()
        }
    }

    #[test]
    fn a_bot_goes_by_its_name_or_the_start_of_its_id() {
        let bots = [
            bot("1a2b0000-0000-4000-8000-000000000001", "Daily review"),
            bot("1a2b0000-1111-4000-8000-000000000002", "Releases"),
            bot("cafe0000-0000-4000-8000-000000000003", "releases "),
            bot("beef0000-0000-4000-8000-000000000004", "cafe"),
        ];
        let find = |typed: &str| find(&bots, typed, "cagents --device lab", false);
        assert_eq!(find("daily REVIEW").unwrap(), bots[0].id);
        assert_eq!(find("1A2B0000-1").unwrap(), bots[1].id);
        // A name comes before an ID.
        assert_eq!(find("cafe").unwrap(), bots[3].id);
        assert_eq!(find("cafe0").unwrap(), bots[2].id);

        let missing = find("bee").unwrap_err();
        assert_eq!(missing.kind, "not_found");
        assert!(
            missing.message.starts_with(
                "No bot has the name or ID \"bee\"; `cagents --device lab bot list` lists them"
            ),
            "{}",
            missing.message
        );
        for (typed, first) in [
            ("releases", "1a2b0000  Releases  "),
            ("1a2b", "1a2b0000-0  Daily review  "),
        ] {
            let several = find(typed).unwrap_err();
            assert_eq!(several.kind, "ambiguous");
            assert!(several.message.contains(first), "{}", several.message);
            assert_eq!(
                several.details.unwrap()["bots"].as_array().unwrap().len(),
                2
            );
        }
    }
}
